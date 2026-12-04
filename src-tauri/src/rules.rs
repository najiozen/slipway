//! Saf (yan etkisiz) kurallar: commit/MR biçimi, dosya sınıflandırma, kontrol çıktısı yorumlama,
//! pipeline eşleme. Hepsi birim testli; I/O yok.

use crate::model::*;
use crate::profile::ProjectProfile;
use crate::domain::*;
#[cfg(test)]
pub use crate::gitlab::{pipeline_status_class, ci_failure_is_infra, classify_retry_response, pipeline_create_denied};
#[cfg(test)]
pub use crate::gitlab::permission_denial_is_sticky;
#[cfg(test)]
pub use crate::gitlab::test_adapter::{pipeline_from_value, pick_pipeline, select_failed_jobs,
    mr_conflicts_at_head, mr_conflicts, base_merge_needed, latest_finished_pipeline,
    base_recovered, ci_retry_not_settled};
use regex::Regex;
use serde_json::Value;
use std::time::Duration;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// ── Commit başlığı / gövdesi ──────────────────────────────────────────────

pub(crate) fn title_regex_profile(profile: &ProjectProfile) -> Regex {
    Regex::new(&profile.commit.title_regex).unwrap_or_else(|_| Regex::new("$^").unwrap())
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn title_regex() -> Regex { title_regex_profile(&ProjectProfile::sample()) }

fn attribution_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(claude|anthropic|co-authored-by|generated with|claude-session|🤖)").unwrap())
}

fn has_emoji(text: &str) -> bool {
    text.chars().any(|c| {
        let code = c as u32;
        (0x1F300..=0x1FAFF).contains(&code) || (0x2600..=0x27BF).contains(&code) || (0x1F000..=0x1F2FF).contains(&code)
    })
}

pub fn commit_title_valid_profile(profile: &ProjectProfile, title: &str, issue_id: &str) -> bool {
    let title = title.trim();
    if title.chars().count() > 130 || has_emoji(title) || attribution_regex().is_match(title) {
        return false;
    }
    match title_regex_profile(profile, ).captures(title) {
        Some(caps) => profile.commit.issue_capture.map(|n| caps.get(n).map(|m| m.as_str()) == Some(issue_id)).unwrap_or(true),
        None => false,
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub fn commit_title_valid(title: &str, issue_id: &str) -> bool { commit_title_valid_profile(&ProjectProfile::sample(), title, issue_id) }

pub fn sanitize_commit_body(body: &str) -> String {
    let kept: Vec<&str> = body
        .lines()
        .filter(|line| !attribution_regex().is_match(line) && !has_emoji(line))
        .collect();
    let mut text = kept.join("\n").trim().to_string();
    // ardışık boş satırları tekle
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    text
}

pub fn fallback_commit_title_profile(profile: &ProjectProfile, issue: &Issue, scope: &str) -> String {
    let kind = profile.commit.type_map.get(&issue.kind).map(String::as_str).unwrap_or(&profile.commit.default_type);
    let scope = if scope.is_empty() { &profile.commit.fallback_scope } else { scope };
    crate::profile::render(&profile.commit.fallback_template, &[("type", kind), ("scope", scope),
        ("summary", &shorten_title(issue.summary.trim(), 70)), ("issue_id", &issue.id)])
}

#[cfg(test)]
#[allow(dead_code)]
pub fn fallback_commit_title(issue: &Issue, scope: &str) -> String { fallback_commit_title_profile(&ProjectProfile::sample(), issue, scope) }

/// Başlığı `limit` karaktere sığdırır. Önce sığan son yan cümle sınırında (virgül, noktalı virgül, iki nokta) keser;
/// yalnız kelime sınırı "..., kat" gibi yarım parça bırakıyordu.
/// Yan cümle sınırı çok kısa kalırsa kelime sınırına düşülür, sondaki bağlaç atılır.
pub fn shorten_title(full: &str, limit: usize) -> String {
    let full = full.split_whitespace().collect::<Vec<_>>().join(" ");
    let tidy = |s: &str| s.trim_end_matches(['.', ' ', ':', ',', ';', '-', '–']).to_string();
    if full.chars().count() <= limit { return tidy(&full); }
    let head: String = full.chars().take(limit + 1).collect();
    // Sınır karakterinden sonra boşluk gelmeli: "B-5:" sınırdır, "12,5" değildir.
    let clause = head.char_indices()
        .filter(|(i, c)| matches!(c, ',' | ';' | ':') && head[*i + c.len_utf8()..].starts_with(' '))
        .map(|(i, _)| i).last();
    if let Some(end) = clause {
        let cut = tidy(&head[..end]);
        if cut.chars().count() >= limit / 2 { return cut; }
    }
    const DANGLING: &[&str] = &["ve", "ile", "veya", "ya", "da", "de", "için", "ama", "ancak", "and", "or", "the", "of"];
    let mut words: Vec<&str> = Vec::new();
    let mut used = 0;
    for word in full.split(' ') {
        let len = word.chars().count() + if words.is_empty() { 0 } else { 1 };
        if used + len > limit { break; }
        used += len;
        words.push(word);
    }
    while words.len() > 1 && words.last().is_some_and(|w| DANGLING.contains(&w.to_lowercase().as_str())) { words.pop(); }
    if words.is_empty() { return tidy(&full.chars().take(limit).collect::<String>()); }
    tidy(&words.join(" "))
}

/// Dokunulan yollardan ekip kalıbındaki `alan` tahmini.
pub fn scope_guess_profile(profile: &ProjectProfile, paths: &[String]) -> String {
    use std::collections::HashMap;
    let mut votes: HashMap<String, usize> = HashMap::new();
    let mut weights: HashMap<String, usize> = HashMap::new();
    for path in paths {
        let mapping = profile.scope_map.iter().find(|m| if m.match_kind == "contains" { path.contains(&m.prefix) } else { path.starts_with(&m.prefix) });
        let scope = mapping.map(|m| if m.scope == "{component}" {
            path.strip_prefix(&m.prefix).unwrap_or(path).split('/').next().unwrap_or(&profile.commit.fallback_scope).to_string()
        } else { m.scope.clone() }).unwrap_or_else(|| path.split('/').next().unwrap_or(&profile.commit.fallback_scope).to_string());
        // Kurala uymayan kök yol (ör. `infra/x.tf`) adı genel bir kovaysa o kovanın ağırlığını alır; yoksa modül sayılır.
        let unmatched_weight = || profile.scope_map.iter().find(|m| m.scope == scope).map(|m| m.weight)
            .unwrap_or(if scope == profile.commit.fallback_scope { 1 } else { 10 });
        weights.insert(scope.clone(), mapping.map(|m| m.weight).unwrap_or_else(unmatched_weight));
        *votes.entry(scope).or_insert(0) += 1;
    }
    // docs/infra/backend/frontend genel kovaları, modül adı varsa ona yenilir
    let mut best: Option<(String, usize)> = None;
    for (scope, count) in votes {
        let weight = count * weights.get(&scope).copied().unwrap_or(1);
        if best.as_ref().map(|b| weight > b.1).unwrap_or(true) {
            best = Some((scope, weight));
        }
    }
    best.map(|b| b.0).unwrap_or_else(|| profile.commit.fallback_scope.clone())
        .to_lowercase()
        .chars()
        .map(|c| match c { 'ç' => 'c', 'ğ' => 'g', 'ı' => 'i', 'ö' => 'o', 'ş' => 's', 'ü' => 'u', c => c })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

#[cfg(test)]
#[allow(dead_code)]
pub fn scope_guess(paths: &[String]) -> String { scope_guess_profile(&ProjectProfile::sample(), paths) }

pub fn commit_message_profile(profile: &ProjectProfile, report: &ClaudeReport, issue: &Issue, scope: &str, ci_fix_round: u32) -> String {
    let title = if commit_title_valid_profile(profile, &report.commit_title, &issue.id) {
        report.commit_title.trim().to_string()
    } else {
        fallback_commit_title_profile(profile, issue, scope)
    };
    let mut body = sanitize_commit_body(&report.commit_body);
    let ci_note = crate::profile::render(&profile.commit.ci_fix_text, &[("round", &ci_fix_round.to_string())]);
    let ci_marker = match profile.commit.ci_fix_marker.trim() {
        "" => profile.commit.ci_fix_text.split("{{").next().unwrap_or_default().trim(),
        marker => marker,
    };
    if ci_fix_round > 0 && !body.contains(ci_marker) {
        if !body.is_empty() { body.push_str("\n\n"); }
        body.push_str(&ci_note);
    }
    let refs = format!("Refs {}.", issue.id);
    if !body.contains(&refs) {
        if !body.is_empty() { body.push_str("\n\n"); }
        body.push_str(&refs);
    }
    format!("{}\n\n{}", title, body)
}

#[cfg(test)]
#[allow(dead_code)]
pub fn commit_message(report: &ClaudeReport, issue: &Issue, scope: &str, ci_fix_round: u32) -> String { commit_message_profile(&ProjectProfile::sample(), report, issue, scope, ci_fix_round) }

// ── git status ayrıştırma ve staging planı ────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct StatusEntry {
    pub code: String,
    pub path: String,
    pub orig: Option<String>,
}

/// `git status --porcelain=v1 -z` çıktısı. Rename/copy kayıtlarında yeni yol, NUL, eski yol gelir.
pub fn parse_porcelain(raw: &str) -> Vec<StatusEntry> {
    let mut entries = Vec::new();
    let mut tokens = raw.split('\0').filter(|t| !t.is_empty());
    while let Some(token) = tokens.next() {
        if token.len() < 3 { continue; }
        let code = token[..2].to_string();
        let path = token[3..].to_string();
        let orig = if code.contains('R') || code.contains('C') { tokens.next().map(str::to_string) } else { None };
        entries.push(StatusEntry { code, path, orig });
    }
    entries
}

#[derive(Default, Debug, PartialEq)]
pub struct StagingPlan {
    pub to_stage: Vec<String>,
    pub unlisted: Vec<String>,
    pub missing: Vec<String>,
    pub ignored: Vec<String>,
}

pub fn is_artifact(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.contains("__pycache__/") || lower.ends_with(".pyc") || lower.contains("node_modules/")
        || lower.starts_with("frontend/dist/") || lower.contains("/dist/") || lower.ends_with(".tsbuildinfo")
        || lower.contains(".pytest_cache") || lower.contains(".vitest") || lower.ends_with(".ds_store")
        || lower.contains("/coverage/") || lower.starts_with("coverage/") || lower.contains(".mypy_cache")
        || lower.contains(".ruff_cache")
}

pub fn is_secret_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower).to_string();
    if name.ends_with(".example") { return false; }
    name.contains(".env") || name.ends_with(".pem") || name.ends_with(".key") || name.contains("credential")
        || name.starts_with("id_rsa") || name.ends_with(".p12") || name.ends_with(".pfx") || name.ends_with(".jks")
        || name.starts_with("secrets.")
}

pub fn safe_rel_path(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.contains('\0') && !path.starts_with(".git/")
        && path != ".git" && !path.split('/').any(|seg| seg == "..") && !path.contains("\\..")
}

/// Çok basit glob: `**/` öneki "herhangi dizin", segment içinde `*` serbest.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn seg_match(pat: &str, seg: &str) -> bool {
        let parts: Vec<&str> = pat.split('*').collect();
        if parts.len() == 1 { return pat == seg; }
        let mut rest = seg;
        for (i, part) in parts.iter().enumerate() {
            if part.is_empty() { continue; }
            match rest.find(part) {
                Some(pos) => {
                    if i == 0 && pos != 0 { return false; }
                    rest = &rest[pos + part.len()..];
                }
                None => return false,
            }
        }
        parts.last().map(|p| p.is_empty() || seg.ends_with(p)).unwrap_or(true)
    }
    if let Some(suffix) = pattern.strip_prefix("**/") {
        let suffix_segs: Vec<&str> = suffix.split('/').collect();
        let path_segs: Vec<&str> = path.split('/').collect();
        if path_segs.len() < suffix_segs.len() { return false; }
        let tail = &path_segs[path_segs.len() - suffix_segs.len()..];
        return suffix_segs.iter().zip(tail).all(|(p, s)| seg_match(p, s));
    }
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    pat_segs.len() == path_segs.len() && pat_segs.iter().zip(&path_segs).all(|(p, s)| seg_match(p, s))
}

pub fn is_magnet_stop(path: &str, globs: &[String]) -> bool {
    globs.iter().any(|g| glob_match(g, path))
}

/// İşi durdurmayan ama MR'da gerekçesiyle anılması gereken mıknatıs dosyalar (ör. settings.py, logging.py).
/// Neredeyse her iş i18n'e dokunduğu için durak listesine konmaz.

pub fn is_magnet_note_profile(profile: &ProjectProfile, path: &str) -> bool {
    profile.magnet_note_globs.iter().any(|g| glob_match(g, path))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn is_magnet_note(path: &str) -> bool { is_magnet_note_profile(&ProjectProfile::sample(), path) }

/// İncelemede diff'i okunmamış değişen dosyalar. Kilit dosyaları ve ikili dosyalar incelemeye gerekmez.
pub fn review_unread(changed: &[String], reviewed: &[String]) -> Vec<String> {
    const SKIP_SUFFIXES: &[&str] = &["package-lock.json", ".lock", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".pdf", ".xlsx", ".svg"];
    let reviewed: Vec<String> = reviewed.iter().map(|r| r.trim().trim_start_matches("./").to_string()).collect();
    changed.iter()
        .filter(|c| !SKIP_SUFFIXES.iter().any(|s| c.ends_with(s)))
        .filter(|c| !reviewed.iter().any(|r| r == *c || r.ends_with(&format!("/{}", c))))
        .cloned().collect()
}

pub fn is_new_migration_profile(profile: &ProjectProfile, path: &str, code: &str) -> bool {
    // Karar dizin ve uzantıyla verilir (adı rakamla başlamayan yeni migration da sayılır); numara ayrı çıkarılır.
    let extension_ok = profile.migrations.as_ref().is_none_or(|m| m.extension.is_empty() || path.ends_with(&m.extension));
    profile.is_migration(path) && extension_ok && (code.contains('A') || code == "??")
}

#[cfg(test)]
#[allow(dead_code)]
pub fn is_new_migration(path: &str, code: &str) -> bool { is_new_migration_profile(&ProjectProfile::sample(), path, code) }

/// Rapor "migration eklendi" diyor ama bu turda yeni dosya yok. Migration dalda önceki bir commit'te eklendiyse
/// (sonraki düzeltme turları raporda bayrağı taşır) iş durmaz: `Ok(not)`. Yalnız dalın eklemediği, tabanda
/// zaten olan bir migration bu turda değiştiyse `Err` (ör. numara zaten başka dalda vardı, iş durdu).
pub fn migration_flag_without_new_file_profile(profile: &ProjectProfile, added_on_branch: &[String], changed_now: &[String]) -> Result<String, String> {
    let foreign: Vec<&String> = changed_now.iter()
        .filter(|p| profile.is_migration(p) && !added_on_branch.contains(p)).collect();
    if !foreign.is_empty() {
        return Err(format!("Tabandaki mevcut migration değişti: {}", foreign.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
    }
    if added_on_branch.is_empty() {
        return Err("Claude migration eklediğini bildirdi ama dalda da bu turda da yeni migration dosyası yok.".into());
    }
    Ok(format!("Migration dalda önceki commit'te eklenmiş, bu turda yeni dosya yok: {}", added_on_branch.join(", ")))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn migration_flag_without_new_file(added_on_branch: &[String], changed_now: &[String]) -> Result<String, String> { migration_flag_without_new_file_profile(&ProjectProfile::sample(), added_on_branch, changed_now) }

/// Taban dal birleştirmesi sürerken git, tabandan gelen değişiklikleri de stage etmiş olur.
/// Yalnız birleştirilen uçtan (MERGE_HEAD) farklı kalan yollar işe aittir; geri kalanı
/// birleştirmenin kendisidir, rapor listesiyle karşılaştırılmaz ve olduğu gibi commit'e girer.
pub fn entries_owned_by_job(porcelain: &[StatusEntry], differs_from_merge_head: &HashSet<String>) -> Vec<StatusEntry> {
    porcelain.iter().filter(|entry| entry.code == "??" || entry.code.contains('U')
        || differs_from_merge_head.contains(&entry.path)
        || entry.orig.as_ref().is_some_and(|orig| differs_from_merge_head.contains(orig)))
        .cloned().collect()
}

/// Birleştirmede işe ait sayılmayan (MERGE_HEAD ile aynı) ama çalışma ağacında stage edilmemiş değişikliği olan yollar.
/// Claude birleşmiş dosyayı taban tarafına geri çevirdiyse (ör. çift etiketi silip `labels.yml`'yi master'la
/// birebir yaptı) bu hal commit'e girmeli; yoksa kontroller düzeltilmiş ağaçta yeşil geçer, commit eski birleşmeyi taşır.
pub fn merge_side_unstaged(porcelain: &[StatusEntry], differs_from_merge_head: &HashSet<String>) -> Vec<String> {
    let owned: HashSet<String> = entries_owned_by_job(porcelain, differs_from_merge_head).into_iter().map(|e| e.path).collect();
    porcelain.iter()
        .filter(|e| !owned.contains(&e.path) && matches!(e.code.chars().nth(1), Some('M' | 'D')))
        .map(|e| e.path.clone()).collect()
}

pub fn staging_plan(listed: &[String], porcelain: &[StatusEntry]) -> StagingPlan {
    let mut plan = StagingPlan::default();
    let listed: Vec<String> = listed.iter().map(|p| p.trim().trim_start_matches("./").to_string()).filter(|p| !p.is_empty()).collect();
    let mut changed: Vec<String> = Vec::new();
    for entry in porcelain {
        changed.push(entry.path.clone());
        if let Some(orig) = &entry.orig { changed.push(orig.clone()); }
    }
    for path in &changed {
        if is_artifact(path) {
            plan.ignored.push(path.clone());
        } else if listed.iter().any(|l| l == path) {
            if !plan.to_stage.contains(path) { plan.to_stage.push(path.clone()); }
        } else {
            plan.unlisted.push(path.clone());
        }
    }
    for path in &listed {
        if !changed.iter().any(|c| c == path) {
            plan.missing.push(path.clone());
        }
    }
    plan
}

// ── Kontrol çıktısı ───────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
pub enum CheckOutcome {
    Pass,
    Related(Vec<FailedTest>),
    UserReview(String),
    Infra(String),
}

pub fn check_outcome_profile(profile: &ProjectProfile, summary: &CheckSummary) -> CheckOutcome {
    if summary.infra_error {
        return CheckOutcome::Infra(summary.infra_message.clone().unwrap_or_else(|| "Kontrol altyapısı hatası".into()));
    }
    if summary.ok {
        return CheckOutcome::Pass;
    }
    // Sonucu belirleyen adımlarda bakılır ve yalnız sonuç kırmızıysa: `baseline-*` ya da uyarı adımı 137 ile ölse de
    // geçen koşu geçmiş sayılır (yoksa onarım, yineleme ve `infra_error` ile duruyordu).
    if let Some(message) = infra_step_failure_profile(profile, summary) {
        return CheckOutcome::Infra(message);
    }
    let related: Vec<FailedTest> = summary
        .failed_tests
        .iter()
        .filter(|t| !is_uncertain_timing(t) && (t.related == Some(true) || matches!(t.classification.as_str(), "related" | "unknown")))
        .cloned()
        .collect();
    if related.is_empty() {
        // test dışı bir adım düşmüş (tsc, build, alembic...): adımın kendisi ilgili sayılır
        let failed_steps: Vec<FailedTest> = summary
            .steps
            .iter()
            .filter(|s| !s.ok)
            // Belirsiz zamanlama testi adım üzerinden yeniden ilgili hata sayılmaz.
            .filter(|s| !summary.failed_tests.iter().any(|t| t.step == s.name && is_uncertain_timing(t)))
            .map(|s| FailedTest {
                file: String::new(),
                name: s.name.clone(),
                step: s.name.clone(),
                area: String::new(),
                message: s.summary.clone(),
                related: Some(true),
                classification: "related".into(),
                reason: "adım başarısız".into(),
                ..Default::default()
            })
            .collect();
        if failed_steps.is_empty() {
            uncertain_timing_stop_message(summary).map(CheckOutcome::UserReview).unwrap_or(CheckOutcome::Pass)
        } else { CheckOutcome::Related(failed_steps) }
    } else {
        CheckOutcome::Related(related)
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub fn check_outcome(summary: &CheckSummary) -> CheckOutcome { check_outcome_profile(&ProjectProfile::sample(), summary) }

/// Kodla ilgisi olmayan altyapı adımları: düşerlerse Claude'a düzeltme turu açılmaz.

/// Adım `ok` sonucunu belirliyor mu? `parse_results.py` ile aynı kural: `baseline-`, `isolate-`, `files-` önekli adımlar
/// ve yalnız uyarı veren `frontend-lint`, `frontend-visual` sonucu kırmızıya çevirmez.
pub fn is_gating_step(name: &str) -> bool {
    !(name.starts_with("baseline-") || name.starts_with("isolate-") || name.starts_with("files-")
        || name == "frontend-lint" || name == "frontend-visual")
}

/// Adım özeti SIGKILL (137, çoğunlukla Docker VM belleği bitti) gösteriyor mu? Özet ya `rc=137` (log boşsa) ya da logun
/// son satırıdır; OOM ile ölen süreçte bu satır çoğunlukla yalnız "Killed" olur.
pub fn step_was_killed(summary: &str) -> bool {
    let t = summary.trim().to_lowercase();
    t.contains("rc=137") || t.contains("exit 137") || t.contains("exit code 137") || t.contains("sigkill")
        || t == "killed" || t.ends_with(": killed") || t.starts_with("killed: 9") || t.ends_with(" killed: 9")
}

/// Adım süre sınırında mı öldürüldü? `timeout` alanı (yeni `parse_results.py`) ya da özetin zaman aşımı izi (alan
/// gelmeden önceki özetler: "zaman aşımı (süre sınırında öldürüldü)" ya da betik log satırı `SLIPWAY_TIMEOUT`).
pub fn step_timed_out(step: &CheckStep) -> bool {
    let t = step.summary.to_lowercase();
    step.timeout || t.contains("zaman aşımı") || t.contains("slipway_timeout")
}

/// Düşen adım altyapı mı? `compose-up`/`role-setup` her zaman; öbürleri `infra: true` ya da 137 (SIGKILL, Docker VM
/// belleği bitti) ile ölmüşse. Süre sınırında öldürülen adım altyapı SAYILMAZ (kabuk `infra` işaretlese de): koddan
/// kaynaklı asılma ya da yavaşlık Claude'a gider, yoksa ön kontrol ve yineleme ~1 sa harcayıp yanıltıcı `infra_error` verir.
pub fn step_is_infra_profile(profile: &ProjectProfile, step: &CheckStep) -> bool {
    profile.infra_steps.contains(&step.name) || (!step_timed_out(step) && (step.infra || step_was_killed(&step.summary)))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn step_is_infra(step: &CheckStep) -> bool { step_is_infra_profile(&ProjectProfile::sample(), step) }

/// Düşen altyapı adımı varsa kısa açıklaması (`step_is_infra`). Bunlar Claude'a gidince turu boşa harcıyordu
/// (metrics.jsonl: 16 infra_error).
pub fn infra_step_failure_profile(profile: &ProjectProfile, summary: &CheckSummary) -> Option<String> {
    let failed: Vec<String> = summary.steps.iter()
        .filter(|s| !s.ok && is_gating_step(&s.name) && step_is_infra_profile(profile, s))
        .map(|s| if s.summary.trim().is_empty() { s.name.clone() } else { format!("{} ({})", s.name, s.summary.trim()) })
        .collect();
    if failed.is_empty() { None } else { Some(format!("Kontrol altyapı adımı düştü: {}", failed.join(", "))) }
}

#[cfg(test)]
#[allow(dead_code)]
pub fn infra_step_failure(summary: &CheckSummary) -> Option<String> { infra_step_failure_profile(&ProjectProfile::sample(), summary) }

/// Claude'un `blocked` gerekçesi ortamın çalışmadığını mı anlatıyor (Docker/Colima erişilemiyor, konteyner ayağa
/// kalkmıyor, bellek, port)? Öyleyse Slipway ön kontrol onarımını koşup Claude'a bir kez daha fırsat verir. İşin konusu
/// docker-compose ya da bir konteyner olabileceği için yalın "docker", "compose", "container" sözcükleri yetmez; ortamın
/// arızasını anlatan ifade aranır ("oom" da "zoom", "room" içinde geçtiği için tek başına sayılmaz).
pub fn blocked_reason_is_infra(reason: &str) -> bool {
    let lower = reason.to_lowercase();
    const MARKERS: &[&str] = &[
        "docker daemon", "cannot connect to the docker", "docker çalışmıyor", "docker erişilemi", "docker'a erişilemi",
        "docker'a bağlanılam", "docker yanıt vermi", "docker is not running", "is the docker daemon running", "docker.sock",
        "colima", "konteyner ayağa kalk", "konteyneri ayağa kalk", "konteyner başlatılam", "container failed to start", "container exited",
        "unhealthy", "minio çalışmıyor", "minio erişilemi", "minio ayağa", "exit 137", "exit code 137", "oomkilled", "oom-kill", "oom kill",
        "out of memory", "bellek yet", "bellek bitti", "address already in use", "port is already allocated",
        "connection refused", "kontrol altyapısı", "test altyapısı çalış", "ortam çalışmıyor", "ortam hazır değil",
        // Kontrol klasöründeki `pytest.sh` ortam arızasında "ALTYAPI HATASI: ..." basar (to_lowercase "ı" yerine "i" verir).
        "altyapı hatası", "altyapi hatasi",
    ];
    // Bağlantı reddi gerçek bir hata da olabilir (ör. dış servis); yalnız yerel servis bağlamında sayılır.
    let local = |m: &str| m != "connection refused" || ["localhost", "127.0.0.1", "postgres", "redis", "minio", "docker", "konteyner", "container"].iter().any(|k| lower.contains(k));
    MARKERS.iter().any(|m| lower.contains(m) && local(m))
}

pub fn preexisting_failures(summary: &CheckSummary) -> Vec<FailedTest> {
    summary.failed_tests.iter()
        .filter(|t| matches!(t.classification.as_str(), "pre-existing" | "flaky"))
        .cloned().collect()
}

// ── MR açıklaması ─────────────────────────────────────────────────────────

fn check(flag: bool) -> &'static str { if flag { "[x]" } else { "[ ]" } }

/// MR kanıtında yalnız CI'da karşılığı olan adımlar; altyapı ve sınıflandırma koşumları gösterilmez.
fn evidence_step(name: &str) -> bool {
    !(name.starts_with("baseline-") || name.starts_with("isolate-") || name.starts_with("compose-") || name == "role-setup")
}

/// "Karne kanıtı" bölümü: CI'daki `check_rule_evidence.py` açıklamada `- Vaka:`, `- Karne önce → sonra:` ya da
/// `- Muaf:` satırı arar. Bölüm yoksa kural ekleyen MR "passed with warnings" ile biter.
pub fn rule_evidence_section_profile(profile: &ProjectProfile, evidence: Option<&RuleEvidence>) -> Option<String> {
    let labels = profile.rule_evidence.as_ref()?;
    let evidence = evidence?;
    let filled = |v: &Option<String>| v.as_deref().map(str::trim).filter(|s| s.chars().any(char::is_alphanumeric)).map(|s| s.replace('\n', " "));
    let lines: Vec<String> = [(&labels.case_label, filled(&evidence.case)), (&labels.before_after_label, filled(&evidence.before_after)), (&labels.exempt_label, filled(&evidence.exempt))]
        .into_iter().filter_map(|(key, value)| value.map(|v| format!("- {}: {}\n", key, v))).collect();
    if lines.is_empty() { return None; }
    Some(format!("## {}\n\n{}", labels.heading, lines.concat().trim_end()))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn rule_evidence_section(evidence: Option<&RuleEvidence>) -> Option<String> { rule_evidence_section_profile(&ProjectProfile::sample(), evidence) }

pub fn mr_description_profile(profile: &ProjectProfile, issue: &Issue, report: &ClaudeReport, evidence: &[EvidenceRun], base: &str, diff_lines: u32,
    magnet: &[String], migration_files: &[String], max_diff_lines: u32) -> String {
    let fragment = |key: &str, default: &str, values: &[(&str, &str)]| {
        crate::profile::render(profile.mr.get(key).map(String::as_str).unwrap_or(default), values)
    };
    let mut testing = String::new();
    let mut backend_summary = fragment("backend_unchanged", "No backend checks.", &[]);
    if let Some(run) = evidence.last() {
        testing.push_str(&fragment("application_run", "- Application checks ({{round}}, {{finished_at}}):\n", &[("round", &run.round), ("finished_at", &run.summary.finished_at)]));
        for step in run.summary.steps.iter().filter(|s| evidence_step(&s.name)) {
            let result = if step.summary.is_empty() { fragment(if step.ok { "passed" } else { "failed" }, if step.ok { "passed" } else { "failed" }, &[]) } else { step.summary.clone() };
            testing.push_str(&format!("  - {}: {}\n", step.name, result));
            if step.name == "backend-unit" && !step.summary.is_empty() { backend_summary = step.summary.clone(); }
        }
        let pre = preexisting_failures(&run.summary);
        if pre.is_empty() { testing.push_str(&fragment("preexisting_none", "- Pre-existing failures: none\n", &[])); }
        else {
            testing.push_str(&fragment("preexisting", "- Pre-existing / flaky failures:\n", &[]));
            for t in pre { testing.push_str(&format!("  - `{}` {} ({})\n", t.file, t.name, t.classification)); }
        }
    } else { testing.push_str(&fragment("no_application_run", "- No application check run.\n", &[])); }
    if report.mr.tests_run.is_empty() { testing.push_str(&fragment("no_session_runs", "- Session tests: none\n", &[])); }
    else {
        testing.push_str(&fragment("session_runs", "- Session tests:\n", &[]));
        for t in &report.mr.tests_run { testing.push_str(&format!("  - `{}` → {}\n", t.command, t.result)); }
    }
    testing.push_str(&fragment("test_check", "", &[("check", check(!report.mr.tests_run.is_empty()))]));
    testing.push_str(&fragment("red_check", "", &[("check", check(report.mr.red_evidence.is_some()))]));
    testing.push_str(&fragment("backend_summary", "", &[("backend_summary", &backend_summary)]));
    let red = report.mr.red_evidence.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
        .unwrap_or_else(|| fragment("no_red", "No red evidence recorded.", &[]));
    let migration = !migration_files.is_empty() || report.migration_added;
    let migration_note = fragment(if migration { "migration" } else { "no_migration" }, "", &[("files", &migration_files.join(", "))]);
    let magnet_note = fragment(if magnet.is_empty() { "no_magnet" } else { "magnet" }, "", &[("files", &magnet.join(", "))]);
    let limit_note = if max_diff_lines > 0 && diff_lines > max_diff_lines { fragment("limit_note", "", &[("limit", &profile.team_diff_limit.to_string())]) } else { String::new() };
    let none = fragment("none", "none", &[]);
    let env = if report.new_env_vars.is_empty() { none.clone() } else { report.new_env_vars.join(", ") };
    let out_of_scope = if report.mr.out_of_scope.is_empty() { none } else { report.mr.out_of_scope.join("; ") };
    let notes = if report.mr.notes.trim().is_empty() { String::new() } else {
        fragment("notes", "{{notes}}", &[("notes", &report.mr.notes.trim().replace('\n', "\n  "))])
    };
    let magnet_reason = if magnet.is_empty() { "-".to_string() } else {
        fragment(if report.mr.notes.trim().is_empty() { "no_magnet_reason" } else { "magnet_reason" }, "See notes", &[])
    };
    let rule_evidence = rule_evidence_section_profile(profile, report.rule_evidence.as_ref()).map(|s| format!("{}\n\n", s)).unwrap_or_default();
    let criteria = criteria_section(&report.criteria).map(|s| format!("{}\n\n", s)).unwrap_or_default();
    let roadmap = report.roadmap_item.as_deref().filter(|s| !s.trim().is_empty()).map(|s| format!("\n\nROADMAP: {}", s.trim())).unwrap_or_default();
    let output = crate::profile::render(&profile.mr_template, &[
        ("rule_evidence", &rule_evidence), ("summary", report.mr.what.trim()), ("roadmap", &roadmap), ("issue_url", &issue.url), ("issue_id", &issue.id),
        ("criteria", &criteria), ("testing", &testing), ("red_evidence", &red), ("base", base), ("migration", &migration_note), ("magnet", &magnet_note),
        ("diff_lines", &diff_lines.to_string()), ("limit_note", &limit_note), ("env", &env), ("out_of_scope", &out_of_scope), ("notes", &notes),
        ("migration_check", check(migration)), ("magnet_check", check(!magnet.is_empty())), ("magnet_reason", &magnet_reason),
        ("env_check", check(!report.new_env_vars.is_empty())), ("prompt_check", check(report.prompt_text_touched)),
        ("changes", report.mr.notes.trim()),
    ]);
    sanitize_commit_body(&output)

}

#[cfg(test)]
#[allow(dead_code)]
pub fn mr_description(issue: &Issue, report: &ClaudeReport, evidence: &[EvidenceRun], base: &str, diff_lines: u32,
    magnet: &[String], migration_files: &[String], max_diff_lines: u32) -> String { mr_description_profile(&ProjectProfile::sample(), issue, report, evidence, base, diff_lines, magnet, migration_files, max_diff_lines) }

// ── Eksiksizlik: kabul ölçütü çizelgesi ve test koşu kanıtı ─────────────

/// Kanıt ya da gerekçe somut mu: boş, çok kısa ya da "yapıldı", "tamam" gibi genel bir söz kanıt sayılmaz.
fn concrete_evidence(text: &str) -> bool {
    const GENERIC: &[&str] = &["yapıldı", "tamam", "tamamlandı", "karşılandı", "uygulandı", "eklendi", "evet", "var", "done", "ok", "met",
        "test edildi", "testler geçti", "bkz. diff", "diff", "kodda", "n/a", "yok"];
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    let lower = lower.trim_end_matches(['.', '!', ' ']);
    if GENERIC.contains(&lower) { return false; }
    // Kısa ama somut kanıt da sayılır: dosya yolu, test adı (`test_a.py`, `x::y`) ya da işlev çağrısı.
    let names_code = trimmed.split_whitespace().map(|t| t.trim_matches(['`', '"', '\'', ',', ';', '(', ')']))
        .any(|t| t.contains('/') || t.contains("::") || t.ends_with("()")
            || [".py", ".ts", ".tsx", ".js", ".jsx", ".sql", ".rs"].iter().any(|ext| t.len() > ext.len() && t.ends_with(ext)));
    let alnum = trimmed.chars().filter(|c| c.is_alphanumeric()).count();
    alnum >= 8 || (names_code && alnum >= 3)
}

/// `deferred` gerekçesi: somut bir söz ya da yerelde kurulamayan ortamın adı ("staging", "canlı").
fn deferral_reason_given(text: &str) -> bool {
    const ENVIRONMENTS: &[&str] = &["staging", "canlı", "prod", "production", "live", "gerçek ortam", "sunucu"];
    let lower = text.trim().to_lowercase();
    concrete_evidence(text) || ENVIRONMENTS.iter().any(|e| lower.contains(e))
}

/// Düzeltme hakkı bitince durma mesajı. Eksiksizlik turunda eksikler mesaja eklenir; kullanıcı "Onayla ve devam et"
/// derken neyi kabul ettiğini görür ve MR notuna eksiklerin kendisi yazılır (yalnız "hak bitti" değil).
pub fn fix_rounds_exhausted_message(used: u32, max: u32, gaps: &[String]) -> String {
    let head = format!("Düzeltme hakkı bitti ({}/{}).", used, max);
    if gaps.is_empty() { head } else { format!("{} Eksikler: {}", head, gaps.join("; ")) }
}

/// Eksiksizlik durmasının mesajından eksikler kısmı; eski biçimli mesajda mesajın kendisi.
pub fn incomplete_gaps(message: &str) -> &str {
    message.split_once(" Eksikler: ").map(|(_, gaps)| gaps).unwrap_or(message).trim()
}

fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { return flat; }
    format!("{}…", flat.chars().take(max.saturating_sub(1)).collect::<String>().trim_end())
}

/// Eksiksizlik turu `max_fix_rounds` hakkından düşmeden mi verilir? Çizelgesi hiç olmayan rapor (eski ikilinin şemasıyla
/// başlamış, yeni ikiliyle sürdürülen iş) iş başına bir kez ücretsiz tur alır; sonraki eksikler hak yer.
pub fn completeness_round_is_free(criteria: &[CriterionCheck], grace_used: bool) -> bool {
    criteria.is_empty() && !grace_used
}

/// Uygulamanın betiklere ve ajana verdiği değişken: `SLIPWAY_<ad>`.
pub fn branded_env(name: &str, value: &str) -> [(String, String); 1] {
    [(format!("SLIPWAY_{}", name), value.to_string())]
}

/// Uygulamanın kendi okuduğu değişken: `SLIPWAY_<ad>`; boşsa yok sayılır.
pub fn branded_var(name: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    lookup(&format!("SLIPWAY_{}", name)).filter(|v| !v.trim().is_empty())
}

/// Kontrol ve ön kontrol betiklerine ayardan giden ortam: `NODE_BIN` (ayarda Node klasörü verildiyse; boşsa betik kendi
/// varsayılanını kullanır) ve yalnız kontrol betiği için `CONTRACT_DRIFT`; ikisi de `SLIPWAY_` önekiyle.
pub fn script_env(node_bin_dir: &str, contract_drift: Option<bool>) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if !node_bin_dir.trim().is_empty() { env.extend(branded_env("NODE_BIN", node_bin_dir.trim())); }
    if let Some(on) = contract_drift { env.extend(branded_env("CONTRACT_DRIFT", if on { "1" } else { "0" })); }
    env
}

// ── Kontrol koşusu: klasör, süre sınırları, taban doğrulaması (G2) ───────

/// Bir kontrol koşusunun dosyaları. check.sh `OUT=dirname(out.json)` alır: out.json ortak `checks/` klasöründeyken
/// aynı anda koşan iki işin `steps.tsv`, `logs/` ve `junit*.xml` dosyaları birbirini eziyordu. Her koşu kendi
/// klasörüne yazar (`checks/<iş>-<zaman>/out.json`); Slipway'in birleşik çıktısı da aynı klasörde (`check.log`).
/// Eski koşuların yolları (`checks/<iş>-<zaman>.json/.log`) iş kayıtlarında olduğu gibi okunur.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckRunPaths { pub dir: PathBuf, pub out_json: PathBuf, pub log: PathBuf }

/// `attempt` 0 ise `<iş>-<zaman>`, değilse `<iş>-<zaman>-<attempt>` (aynı saniyede ikinci koşu klasörü paylaşmasın).
pub fn check_run_paths(checks_root: &Path, issue_id: &str, stamp: &str, attempt: u32) -> CheckRunPaths {
    let name = if attempt == 0 { format!("{}-{}", issue_id, stamp) } else { format!("{}-{}-{}", issue_id, stamp, attempt) };
    let dir = checks_root.join(name);
    CheckRunPaths { out_json: dir.join("out.json"), log: dir.join("check.log"), dir }
}

/// Koşu bitince silinebilecek ara dosya: büyük `junit*.xml` ve `vitest*.json`. Özet (out.json, failures.md, adım
/// logları) bunlardan üretildi; backend takımının junit'i koşu başına ~13 MB ve artık her koşu ayrı klasörde kalıyor.
pub const RUN_FILE_KEEP_BYTES: u64 = 1024 * 1024;
pub fn run_file_prunable(name: &str, bytes: u64) -> bool {
    bytes > RUN_FILE_KEEP_BYTES
        && ((name.starts_with("junit") && name.ends_with(".xml")) || (name.starts_with("vitest") && name.ends_with(".json")))
}

/// check.sh'in bütçeden (`SLIPWAY_BUDGET_S`) bağımsız kendi sınırlarıyla koşan adımları: backend runner, contract-drift
/// (gerekirse tabanda bir kez daha) ve taban sınıflandırması. Slipway'in kontrol süre sınırı bunların toplamından kısa
/// olursa betiğin kendi sınırı (`timeout: true`, temiz özet) yerine Slipway'in KILL'i işler: koşu boşa gider, hata
/// `needs_attention`'a düşer.
pub const CHECK_CONTRACT_DRIFT_CAP_S: u64 = 600;
pub const CHECK_BASELINE_TOTAL_S: u64 = 900;
pub const CHECK_BACKEND_MIN_CAP_S: u64 = 3900;
/// Backend kilidi beklemesi (`acquire_lock backend 600`).
const CHECK_LOCK_WAIT_S: u64 = 600;
/// Taban worktree'si açma adımının sınırı (`baseline-worktree`, 300 sn) ve taban yığınının kalkması.
const CHECK_BASELINE_SETUP_S: u64 = 300;
/// Ucuz adımlar, compose-up/down, özetin yazılması.
const CHECK_SLACK_S: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CheckLimits {
    /// Slipway'in check.sh'i bekleyeceği süre (sn).
    pub total_s: u64,
    /// check.sh'e giden `SLIPWAY_BACKEND_CAP_S`.
    pub backend_cap_s: u64,
    /// Ayar (`check_timeout_minutes`) sınırların toplamından kısaydı, yükseltildi.
    pub raised: bool,
}

/// Ayardaki kontrol süre sınırından betik sınırları: sabit pay (kilit, contract-drift iki kez, taban kurulumu ve
/// sınıflandırması, ucuz adımlar) ayrılır, kalan backend runner'ındır. Backend en az `CHECK_BACKEND_MIN_CAP_S` alır;
/// ayar buna yetmiyorsa süre sınırı yükseltilir (config.json'a yazılmaz). Böylece iki sınır her zaman tutarlı.
pub fn check_limits(config_minutes: u64) -> CheckLimits {
    let reserve = CHECK_LOCK_WAIT_S + 2 * CHECK_CONTRACT_DRIFT_CAP_S + CHECK_BASELINE_SETUP_S + CHECK_BASELINE_TOTAL_S + CHECK_SLACK_S;
    let wanted = config_minutes.saturating_mul(60);
    let minimum = CHECK_BACKEND_MIN_CAP_S + reserve;
    let total_s = wanted.max(minimum);
    CheckLimits { total_s, backend_cap_s: total_s - reserve, raised: wanted < minimum }
}

/// Sınırların check.sh'e (ve tek başına baseline.sh'e) giden ortamı. Betik değişkeni tanımıyorsa (eski sürüm) yok sayar.
pub fn check_limit_env(limits: &CheckLimits) -> Vec<(String, String)> {
    [("BACKEND_CAP_S", limits.backend_cap_s), ("CONTRACT_DRIFT_CAP_S", CHECK_CONTRACT_DRIFT_CAP_S), ("BASELINE_TOTAL_S", CHECK_BASELINE_TOTAL_S)]
        .into_iter().flat_map(|(name, value)| branded_env(name, &value.to_string())).collect()
}

/// Tek başına `baseline.sh` için bekleme sınırı: kilit, taban yığını ve worktree'si, sınıflandırma, özet.
pub fn baseline_verify_timeout_s() -> u64 {
    CHECK_LOCK_WAIT_S + 2 * CHECK_BASELINE_SETUP_S + CHECK_BASELINE_TOTAL_S + CHECK_SLACK_S
}

/// Düşen test tabanda doğrulanmadı: heuristic onu işe bağlamadı (`related` true değil) ve taban karşılaştırması da
/// sınıflandıramadı (`unknown`: taban koşmadı, süre bitti ya da izole koşum yok).
pub fn is_unverified(test: &FailedTest) -> bool {
    test.related != Some(true) && test.classification == "unknown"
}

pub fn is_uncertain_timing(test: &FailedTest) -> bool {
    test.classification == "uncertain_timing"
}

/// Zamanlama belirsizliği testleri affetmez; açık doğrulanamayan-test istisnası da bunu geçiremez.
pub fn uncertain_timing_stop_message(summary: &CheckSummary) -> Option<String> {
    if summary.ok { return None; }
    let keys: Vec<String> = summary.failed_tests.iter().filter(|t| is_uncertain_timing(t)).map(failed_test_key).collect();
    if keys.is_empty() { return None; }
    Some(format!("Şu düşen testler zamanlamada belirsiz kaldı: {}. Eş yükte karşılaştırma tutarlı dal gerilemesi göstermedi; iş kullanıcı incelemesi için durduruldu. Bu testler için Claude düzeltme turu açılmaz ve push yapılmaz; allow_unverified_unchanged_tree ayarı bu sınıfı geçirmez.", keys.join(", ")))
}

/// Kabuk özetindeki taban sınıflandırması durumu (`baseline`: done | partial | skipped | not_needed) sınıflandırmanın
/// yapılamadığını mı söylüyor? Alan yoksa (eski check.sh) bilinmiyor sayılır: karar `unknown` testlere bakar.
pub fn baseline_incomplete(summary: &CheckSummary) -> bool {
    matches!(summary.baseline.as_str(), "partial" | "skipped") || summary.failed_tests.iter().any(is_unverified)
}

/// Slipway'in Claude turu açmadan önce tabanda bir kez kendisi doğrulatacağı testler. Yalnız tur SADECE doğrulanmamış
/// testler yüzünden açılacaksa: işe bağlı test (`related`) ya da kendi testi olmayan düşen adım (tsc, build, alembic,
/// contract-drift) varsa tur zaten açılır, doğrulanmamışlar Claude'a "tabanda doğrulanamadı" notuyla gider.
/// `unknown` doğrudan ilgili sayılsaydı master'da da düşen kararsız bir zamanlama testi gereksiz bir Claude
/// turu açtırırdı.
pub fn baseline_verification_targets_profile(profile: &ProjectProfile, summary: &CheckSummary) -> Vec<FailedTest> {
    if summary.ok || summary.infra_error || infra_step_failure_profile(profile, summary).is_some() { return Vec::new(); }
    let unverified: Vec<FailedTest> = summary.failed_tests.iter().filter(|t| is_unverified(t)).cloned().collect();
    if unverified.is_empty() { return unverified; }
    let confirmed = summary.failed_tests.iter().any(|t| t.related == Some(true) || t.classification == "related");
    let bare_step = summary.steps.iter().any(|s| !s.ok && is_gating_step(&s.name) && !summary.failed_tests.iter().any(|t| t.step == s.name));
    if confirmed || bare_step { Vec::new() } else { unverified }
}

#[cfg(test)]
#[allow(dead_code)]
pub fn baseline_verification_targets(summary: &CheckSummary) -> Vec<FailedTest> { baseline_verification_targets_profile(&ProjectProfile::sample(), summary) }

/// Günlük ve istem için taban sınıflandırması notu; sınıflandırma tamamsa `None`.
pub fn baseline_note(summary: &CheckSummary) -> Option<String> {
    if !baseline_incomplete(summary) { return None; }
    let unverified = summary.failed_tests.iter().filter(|t| is_unverified(t)).count();
    let state = if summary.baseline.is_empty() { "bilinmiyor" } else { summary.baseline.as_str() };
    let reason = summary.baseline_reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    Some(format!("taban sınıflandırması {}{}; {} test tabanda doğrulanamadı", state,
        reason.map(|r| format!(" ({})", clip(r, 200))).unwrap_or_default(), unverified))
}

/// Düşen testin iş kaydında saklanan anahtarı (`dosya::ad`).
pub fn failed_test_key(test: &FailedTest) -> String {
    format!("{}::{}", test.file, test.name)
}

/// Kapalı istisna, MR onayından ve Claude notlarından bağımsızdır. Eski kayıtta kabul edilmiş testler de durdurur.
pub fn unverified_stop_message(allow_unverified: bool, summary: Option<&CheckSummary>, accepted: &[String]) -> Option<String> {
    if allow_unverified { return None; }
    let mut keys = accepted.to_vec();
    if let Some(summary) = summary.filter(|s| !s.ok) {
        for test in summary.failed_tests.iter().filter(|t| is_unverified(t)) {
            let key = failed_test_key(test);
            if !keys.contains(&key) { keys.push(key); }
        }
    }
    if keys.is_empty() { return None; }
    Some(format!("Şu düşen testler tabanda doğrulanamadı: {}. Doğrulanamayan testlerle geçiş ayarı (allow_unverified_unchanged_tree) kapalı; iş kullanıcı incelemesi için durduruldu, Claude düzeltme turu açılmadı. MR notu kabul sayılmaz.", keys.join(", ")))
}

/// Yalnız tabanda doğrulanamayan testler yüzünden açılan Claude turundan sonra kontrolün bir kez geçilmesi
/// (`bench_fix_used` gibi tek seferlik çıkış). `prev`: o turda Claude'a giden doğrulanamayan testlerin anahtarları.
/// Koşul: düşenlerin hepsi yine doğrulanamayan testler (işe bağlı test, kendi testi olmayan düşen adım, altyapı yok,
/// `baseline_verification_targets` ile aynı ölçüt), hepsi o turda gönderilenler arasında ve ağaç o turdan beri
/// değişmedi ya da Claude notunda her birini andı (işle ilgisiz dedi). `Some`: geçilen testlerin anahtarları; onay
/// ayarı ayrıca uygulanır, test listesi MR notuna ve onay ekranına yazılır. Yoksa her tur aynı `unknown` testle tam kontrol (en az
/// 120 dk) yeniden koşuyor, iş `max_fix_rounds` ya da döngü bekçisiyle 6-10 saat sonra duruyordu (G2 incelemesi).
#[cfg(test)]
pub fn unverified_only_repeat(allow_unverified: bool, prev: &[String], summary: &CheckSummary, tree_changed: bool, notes: &str) -> Option<Vec<String>> {
    unverified_only_repeat_profile(&ProjectProfile::sample(), allow_unverified, prev, summary, tree_changed, notes)
}

pub fn unverified_only_repeat_profile(profile: &ProjectProfile, allow_unverified: bool, prev: &[String], summary: &CheckSummary, tree_changed: bool, notes: &str) -> Option<Vec<String>> {
    if !allow_unverified || prev.is_empty() || summary.failed_tests.iter().any(is_uncertain_timing) { return None; }
    let targets = baseline_verification_targets_profile(profile, summary);
    if targets.is_empty() { return None; }
    if !targets.iter().all(|t| prev.contains(&failed_test_key(t))) { return None; }
    let mentioned = |t: &FailedTest| {
        let short = t.name.rsplit("::").next().unwrap_or("").trim();
        let base = t.file.rsplit('/').next().unwrap_or("").trim();
        // Kısa adlar ("t", "run") nota tesadüfen girer; anılmış saymak için en az 6 karakter.
        (short.chars().count() >= 6 && notes.contains(short)) || (base.chars().count() >= 6 && notes.contains(base))
    };
    if tree_changed && !targets.iter().all(mentioned) { return None; }
    Some(targets.iter().map(failed_test_key).collect())
}

/// `baseline.sh` taban doğrulamasını yapamadı mı: çıkış 2 (kabuk sözleşmesi: Docker yok, kilit alınamadı, taban
/// commit'i ya da worktree yok) ya da yazdığı özet altyapı hatalı. Bu durumda dalın özeti değişmeden kalır; altyapı
/// hatası dalın kontrolüne taşınırsa Slipway tam kontrolü yineleyip `infra_error` ile dururdu.
pub fn baseline_verify_infra(code: i32, fresh: Option<&CheckSummary>) -> bool {
    code == 2 || fresh.is_some_and(|f| f.infra_error)
}

const UNVERIFIED_NOTE_PREFIX: &str = "Tabanda doğrulanamayan düşen test:";

/// MR notundaki tek seferlik geçiş satırını günceller: eskisini çıkarır, `note` varsa ekler.
pub fn with_unverified_note(notes: &str, note: Option<&str>) -> String {
    let mut kept: Vec<&str> = notes.lines().filter(|l| !l.trim_start_matches(['-', ' ']).starts_with(UNVERIFIED_NOTE_PREFIX)).collect();
    while kept.last().is_some_and(|l| l.trim().is_empty()) { kept.pop(); }
    let mut out = kept.join("\n");
    if let Some(note) = note { out.push_str(&format!("{}- {}", if out.is_empty() { "" } else { "\n" }, note)); }
    out
}

/// Tek seferlik geçişin MR notu ve onay ekranı satırı.
pub fn unverified_pass_note(keys: &[String]) -> String {
    let names: Vec<&str> = keys.iter().take(5).map(|k| k.as_str()).collect();
    let more = if keys.len() > 5 { format!(" ve {} test daha", keys.len() - 5) } else { String::new() };
    format!("{} {}{}. Claude düzeltme turunda işle ilgisiz buldu, test yine doğrulanamadan düştü; yerel kontrol bu testlerle geçmiş sayıldı. Push'tan önce bakın.",
        UNVERIFIED_NOTE_PREFIX, names.join(", "), more)
}

/// Rapordaki kabul ölçütü çizelgesinin kabul edilmeyen yönleri. Boş liste: çizelge tamam. `not_met`, kanıtsız `met`
/// ve gerekçesiz `deferred` raporu geri çevirir; Slipway düzeltme turu açar.
pub fn criteria_problems(criteria: &[CriterionCheck]) -> Vec<String> {
    if criteria.is_empty() {
        return vec!["kabul ölçütü çizelgesi (`criteria`) boş: iş açıklaması ve yorumlardaki ölçütler numaralı listelenmedi".into()];
    }
    let mut problems = Vec::new();
    for (i, c) in criteria.iter().enumerate() {
        let n = i + 1;
        let name = clip(&c.criterion, 80);
        if !c.criterion.chars().any(char::is_alphanumeric) { problems.push(format!("ölçüt {}: metin boş", n)); continue; }
        match c.status.trim() {
            "met" if !concrete_evidence(&c.evidence) => problems.push(format!("ölçüt {} ({}): `met` ama somut kanıt yok (dosya/fonksiyon, test adı ya da komut çıktısı yaz)", n, name)),
            "met" => {}
            "not_met" => problems.push(format!("ölçüt {} ({}): karşılanmadı", n, name)),
            "deferred" if !deferral_reason_given(&c.evidence) => problems.push(format!("ölçüt {} ({}): `deferred` ama neden yerelde doğrulanamadığı yazılmadı", n, name)),
            "deferred" => {}
            other => problems.push(format!("ölçüt {} ({}): geçersiz durum `{}` (met, not_met ya da deferred)", n, name, other)),
        }
    }
    problems
}

/// MR açıklamasına giren kısa çizelge. CI açıklamayı ~2700 karakterde kestiği için hücreler kısaltılır, en çok 15 satır.
pub fn criteria_section(criteria: &[CriterionCheck]) -> Option<String> {
    if criteria.is_empty() { return None; }
    let cell = |text: &str, max: usize| clip(&text.replace('|', "/"), max);
    let mut out = String::from("## Kabul ölçütleri\n\n| # | Ölçüt | Durum | Kanıt |\n|---|---|---|---|\n");
    for (i, c) in criteria.iter().take(15).enumerate() {
        let status = match c.status.trim() { "met" => "karşılandı", "not_met" => "karşılanmadı", "deferred" => "ertelendi", other => other };
        out.push_str(&format!("| {} | {} | {} | {} |\n", i + 1, cell(&c.criterion, 90), status, cell(&c.evidence, 110)));
    }
    if criteria.len() > 15 { out.push_str(&format!("| … | ve {} ölçüt daha | | |\n", criteria.len() - 15)); }
    Some(out.trim_end().to_string())
}

/// Koşu kanıtı istenen test dosyası mı: pytest (`test_*.py`, `*_test.py`) ve vitest (`*.test.*`, `*.spec.*`) dosyaları.
/// Uçtan uca (Playwright, `e2e/`) testleri yerel yığınsız koşulamaz, istenmez.
pub fn is_test_file(path: &str) -> bool {
    if path.split('/').any(|part| part == "e2e") { return false; }
    let name = path.rsplit('/').next().unwrap_or(path);
    let script = [".ts", ".tsx", ".js", ".jsx", ".mts", ".mjs"].iter().any(|ext| name.ends_with(ext));
    (name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py")))
        || (script && (name.contains(".test.") || name.contains(".spec.")))
}

/// `tests_run` sonucu koşunun gerçekleşmediğini mi söylüyor ("koşulamadı: <neden>").
fn result_not_run(result: &str) -> bool {
    let lower = result.trim().to_lowercase();
    lower.is_empty() || ["koşulamadı", "koşulmadı", "çalıştırılamadı", "not run", "could not run"].iter().any(|m| lower.contains(m))
}

/// Komut bu test dosyasını koşuyor mu. Koşucu (vitest, jest, pytest, kontrol klasöründeki `pytest.sh`) sonrasındaki yol
/// argümanları dosyanın kendisi ya da üst klasörüyse sayılır; yol verilmemişse koşucunun alanındaki tüm takım sayılır
/// (`pytest.sh` yolsuz `tests/unit` koşar).
pub fn command_covers(command: &str, path: &str) -> bool {
    let backend = path.starts_with("backend/");
    let frontend = path.starts_with("frontend/");
    let rel = path.strip_prefix("backend/").or_else(|| path.strip_prefix("frontend/")).unwrap_or(path);
    let tokens: Vec<&str> = command.split(|c: char| c.is_whitespace() || c == ';')
        .map(|t| t.trim_matches(['"', '\'', '`'])).filter(|t| !t.is_empty()).collect();
    let path_like = |t: &str| t.contains('/') || t == "tests" || t == "src"
        || [".py", ".ts", ".tsx", ".js", ".jsx"].iter().any(|ext| t.ends_with(ext));
    for (i, token) in tokens.iter().enumerate() {
        let runner = token.rsplit('/').next().unwrap_or(token);
        // `npm test`, `npm run test`, `pnpm test`, `yarn test` arayüzde vitest koşar; yol argümanları ondan sonra gelir.
        let script_skip = if matches!(runner, "npm" | "pnpm" | "yarn") {
            match (tokens.get(i + 1).copied(), tokens.get(i + 2).copied()) {
                (Some("test"), _) => Some(1),
                (Some("run"), Some("test")) => Some(2),
                _ => None,
            }
        } else { None };
        if let Some(skip) = script_skip {
            if backend { continue; }
            let args: Vec<String> = tokens[i + 1 + skip..].iter().take_while(|t| !matches!(**t, "&&" | "||" | "|"))
                .filter(|t| !t.starts_with('-') && !t.contains('=') && path_like(t))
                .map(|t| t.trim_start_matches("./").trim_end_matches('/').to_string()).filter(|t| !t.is_empty()).collect();
            if args.is_empty() || args.iter().any(|a| path == a || rel == a || path.starts_with(&format!("{}/", a)) || rel.starts_with(&format!("{}/", a))
                || path.ends_with(&format!("/{}", a)) || path.contains(&format!("/{}/", a))) {
                return true;
            }
            continue;
        }
        let front_runner = matches!(runner, "vitest" | "jest");
        if !front_runner && !matches!(runner, "pytest" | "pytest.sh") { continue; }
        if (front_runner && backend) || (!front_runner && frontend) { continue; }
        let args: Vec<String> = tokens[i + 1..].iter().take_while(|t| !matches!(**t, "&&" | "||" | "|"))
            .filter(|t| !t.starts_with('-') && !t.contains('=') && path_like(t))
            .map(|t| t.split("::").next().unwrap_or(t).trim_start_matches("./").trim_end_matches('/').to_string())
            .filter(|t| !t.is_empty()).collect();
        let args = if args.is_empty() && runner == "pytest.sh" { vec!["tests/unit".to_string()] } else { args };
        if args.is_empty() { return true; }
        if args.iter().any(|a| path == a || rel == a || path.starts_with(&format!("{}/", a)) || rel.starts_with(&format!("{}/", a))
            || path.ends_with(&format!("/{}", a)) || path.contains(&format!("/{}/", a))) {
            return true;
        }
    }
    false
}

/// Diff'teki test dosyalarından koşu kanıtı (komut + gerçekleşmiş sonuç) olmayanlar.
pub fn tests_without_run_evidence(test_files: &[String], runs: &[TestRun]) -> Vec<String> {
    test_files.iter()
        .filter(|f| !runs.iter().any(|r| !result_not_run(&r.result) && command_covers(&r.command, f)))
        .cloned().collect()
}

/// Koşu kanıtı eksikliğinin sebebi ortam mı: raporda ortam arızası yüzünden "koşulamadı" denmiş bir koşu var.
/// Öyleyse düzeltme turundan önce ön kontrol ortamı onarır (R1b yolu).
pub fn unrun_tests_blamed_on_infra(unrun: &[String], runs: &[TestRun]) -> bool {
    // Yalnız kanıtı eksik dosyayı kapsayan koşu sayılır; başka bir dosyanın altyapı düşüşü onarım açmaz.
    runs.iter().any(|r| result_not_run(&r.result) && blocked_reason_is_infra(&r.result) && unrun.iter().any(|f| command_covers(&r.command, f)))
}

// ── Pipeline ──────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum PipelineClass { Pending, Running, Success, Failed, Canceled, Skipped, Manual }

/// Pipeline beklemesi aşıldı mı. Sınır pipeline'ın koşma süresine uygulanır; kuyruk beklemesi ve yeniden başlatılan
/// pipeline sınırı tüketmez (ör. #831 kuyrukta 75 dk bekledi, #848 koşarken toplam 90 dk doldu, düşüşü görülmedi).
/// Toplam bekleme yine de sınırın üç katında kesilir.
pub fn pipeline_wait_exceeded(running_for: Option<Duration>, total: Duration, limit: Duration) -> bool {
    running_for.map(|d| d > limit).unwrap_or(false) || total > limit * 3
}

/// Koşma süresinin başlangıcı (`running_since`) güncellenir. Kuyrukta bekleyen başka bir pipeline (ör. kararsız test
/// için yeniden başlatılan) eskisinin koşma süresini devralmaz; sınır yeni pipeline koşmaya başlayınca yeniden işler.
pub fn running_since_next<T: Copy>(previous: Option<(u64, T)>, id: u64, class: PipelineClass, now: T) -> Option<(u64, T)> {
    match (class, previous) {
        (PipelineClass::Running, Some((seen, at))) if seen == id => Some((seen, at)),
        (PipelineClass::Running, _) => Some((id, now)),
        (_, Some((seen, at))) if seen == id => Some((seen, at)),
        _ => None,
    }
}

// Sağlayıcıdan bağımsız CI ve değişiklik isteği kararları.
pub fn check_status_class(status: &CiStatus) -> PipelineClass {
    match status {
        CiStatus::Running => PipelineClass::Running,
        CiStatus::Success => PipelineClass::Success,
        CiStatus::Failed => PipelineClass::Failed,
        CiStatus::Canceled | CiStatus::Canceling => PipelineClass::Canceled,
        CiStatus::Skipped => PipelineClass::Skipped,
        CiStatus::Manual => PipelineClass::Manual,
        _ => PipelineClass::Pending,
    }
}

/// Verilen SHA'ya ait en yeni pipeline (liste GitLab'dan yeni→eski gelir).
pub fn pick_check(list: &[CheckRun], sha: &str) -> Option<CheckRun> {
    list.iter().filter(|p| p.sha.as_deref() == Some(sha)).max_by_key(|p| p.id).cloned()
}

/// Taban dal pipeline listesinden (yeni→eski) en yeni bitmiş (başarılı ya da düşmüş) pipeline.
pub fn latest_finished_check(list: &[CheckRun]) -> Option<CheckRun> {
    list.iter().filter(|p| matches!(p.status, CiStatus::Success | CiStatus::Failed))
        .max_by_key(|p| p.id).cloned()
}

pub fn select_failed_checks(jobs: &[CheckJob]) -> (Vec<FailedCheck>, Vec<FailedCheck>) {
    jobs.iter().filter(|j| j.status == CiStatus::Failed).map(FailedCheck::from)
        .partition(|j| !j.allow_failure)
}

/// Açık değişiklik isteği taban dalla çakışıyor mu. Pipeline yeşil olsa da
/// çakışan MR birleştirilemez; Slipway işi taban eşitlemesinden yeniden açar (ör. başka bir iş taban dala aynı envanter
/// kaydını farklı etiketle ekledi, MR yeşilken çakıştı, Slipway fark etmedi).
/// Pipeline izlenirken çakışma: yalnız MR başı izlenen commit'se ve GitLab kesin `conflict` diyorsa. Push'tan hemen
/// sonra sağlayıcı eski başın çatışma bilgisini bir süre taşır (ör. yeni commit push edilince eski çakışma
/// görüldü, iş boşuna taban eşitlemesine ve onaya döndü).
pub fn change_conflicts_at_head(cr: &ChangeRequest, sha: &str) -> bool {
    cr.state == CrState::Open && cr.head_sha.as_deref() == Some(sha) && cr.mergeable == Mergeable::Conflict
}

pub fn change_conflicts(cr: &ChangeRequest) -> bool {
    cr.state == CrState::Open && (cr.mergeable == Mergeable::Conflict || cr.has_conflicts)
}

/// Push edilmiş dalda, geride kalan taban dal birleştirilsin mi. `enabled` (ayar `base_sync_on_conflict_only`) açıkken
/// açık MR çakışmıyorsa ve başının pipeline'ı yeşilse birleştirilmez: "taban ilerledi" diye birleşim commit'i ve yeni
/// pipeline gerekmez, GitLab birleştirirken tabanı zaten alır. MR okunamadıysa, çakışıyorsa ya da pipeline yeşil
/// değilse (kırık, koşuyor, yok) eski davranış: birleştirilir (taban kırık beklemesinden dönüşte düzeltme tabandadır).
/// `local_conflict`: push edilecek yerel HEAD'in güncel tabanla çakışıp çakışmadığı (`git merge-tree`, bkz.
/// `merge_tree_conflict`). Sağlayıcı uzaktaki eski başa bakar ve taban yeni ilerlediyse hesaplama sürüyor diyebilir;
/// bu yüzden yerel çakışma tek başına yeter, yerel denetim yapılamadıysa (`None`) temkinli taraf: birleştirilir.
pub fn change_base_merge_needed(enabled: bool, cr: Option<&ChangeRequest>, local_conflict: Option<bool>) -> bool {
    if local_conflict != Some(false) { return true; }
    let Some(cr) = cr.filter(|_| enabled) else { return true };
    if cr.state != CrState::Open || change_conflicts(cr) { return true; }
    !matches!(cr.head_status, Some(CiStatus::Success | CiStatus::Skipped | CiStatus::Manual))
}

/// Taban kırık beklemesi bitti mi: kırık görülenden daha yeni bitmiş taban pipeline'ında beklenen her job koşmuş ve
/// `success`. Job o pipeline'da hiç yoksa (yol kuralıyla atlanmış) karar verilmez, beklenir.
pub fn base_checks_recovered(waited: &[String], broken_pipeline: u64, latest_pipeline: u64, jobs: &[CheckJob]) -> bool {
    latest_pipeline > broken_pipeline && !waited.is_empty() && waited.iter().all(|name|
        jobs.iter().any(|j| j.name.as_deref() == Some(name.as_str()) && j.status == CiStatus::Success))
}

/// Yeniden koşu sonuçlanmadı, pipeline'ın "failed" görünümüne güvenilmez (GitLab durumu geç günceller). Bekleme yalnız
/// yeniden koşan job'lara bakar: yanıttan bilinen yeni kimlik ya da yeniden koşturulan job'un adıyla, eskisinden büyük
/// kimlikle görünen job bitmemişse. Ayrıca bu commit'te yeniden koşu denenmişken pipeline "failed" ama düşen
/// engelleyici job yok ve bitmemiş job varsa da beklenir: "yalnız allow_failure düştü" yeşili verilmez (yanıtı
/// okunamayan koşuda eski job `include_retried=false` ile gizlenir, yeni job henüz düşmemiştir). İz yoksa bekletmez.
pub fn retry_checks_not_settled(jobs: &[CheckJob], watch: Option<&RetryWatch>, blocking_empty: bool) -> bool {
    let Some(watch) = watch else { return false };
    jobs.iter().any(|job| {
        let unfinished = matches!(job.status, CiStatus::Created | CiStatus::WaitingForResource | CiStatus::Preparing
            | CiStatus::Pending | CiStatus::Scheduled | CiStatus::Running);
        unfinished && (blocking_empty || watch.new_ids.contains(&job.id)
            || watch.retried.iter().any(|(name, old)| name == job.name.as_deref().unwrap_or_default() && job.id > *old))
    })
}

pub fn failed_checks_all_infra(blocking: &[FailedCheck], traces: &[(u64, String)]) -> bool {
    !blocking.is_empty() && blocking.iter().all(|job| match &job.failure {
        FailureKind::Infra => true,
        FailureKind::Unknown(reason) if reason.trim().is_empty() =>
            traces.iter().find(|(id, _)| *id == job.id).is_some_and(|(_, tail)| ci_trace_is_infra(tail)),
        _ => false,
    })
}

/// Slot beklendikten sonra CI düzeltme turu açılır mı.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CiFixGate {
    /// Düşen pipeline hâlâ en son pipeline ve durumu `failed` (ya da en son pipeline okunamadı): tur açılır.
    Open,
    /// MR'ın başı düşen pipeline'ın commit'i değil: tur açılmaz, güncel baş izlenir.
    HeadMoved,
    /// En son pipeline başka bir pipeline ya da durumu `failed` değil (koşuyor, yeşil, iptal, atlandı): izlemeye dönülür.
    PipelineMoved,
}

/// Slot beklenirken MR başı değişen, yeniden koşan, yeşile dönen, iptal edilen ya da yerini başka pipeline'a bırakan düşüş
/// düzeltilmez; karar normal izleyiciye kalır. Tur yalnız aynı pipeline hâlâ `failed` ise ya da en son pipeline hiç
/// okunamadıysa açılır. MR başı okunamadıysa (`None`) yerel HEAD ile seçilen `latest` tek başına karar verir.
pub fn ci_fix_gate(failed_pipeline_id: u64, failed_sha: &str, mr_head: Option<&str>, latest: Option<(u64, &str)>) -> CiFixGate {
    if let Some(head) = mr_head.filter(|h| !h.is_empty()) {
        if head != failed_sha { return CiFixGate::HeadMoved; }
    }
    match latest {
        None => CiFixGate::Open,
        Some((id, "failed")) if id == failed_pipeline_id => CiFixGate::Open,
        Some(_) => CiFixGate::PipelineMoved,
    }
}

/// Saklı CI düzeltmesi Claude'a verilmeden hemen önce güncel pipeline'a göre ne yapılır.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StoredCiFix {
    /// GitLab okunamadı (son pipeline ya da job listesi): saklı düzeltme olduğu gibi verilir.
    Keep,
    /// Aynı pipeline hâlâ kod hatasıyla düşük: tur güncel job listesi ve güncel izlerle açılır.
    Refresh,
    /// MR başı değişti ya da pipeline artık düzeltilecek düşüş değil: saklı düzeltme atılır, izlemeye dönülür.
    Moved(CiFixGate),
    /// Güncel düşen engelleyici job'ların hepsi altyapı: Claude'a gidilmez, izleyici yeniden koşuyu ya da durmayı uygular.
    AllInfra,
    /// Güncel listede düşen engelleyici job yok (yalnız allow_failure): izleyici yeşil sayar.
    NoBlocking,
}

/// Bellekte ya da yeniden denemede saklı duran CI düzeltmesi bayat olabilir: ortam onarımı, kullanım sınırı beklemesi ya
/// da "Kaldığı yerden devam et" saatler sonra aynı istemi verir. Örnek: saatler önceki
/// `stuck_pending_no_matching_runners` izleri yeniden gönderildi; o job'lar çoktan yeşildi, tek düşen job
/// `runner_interrupted` idi. Claude "yeni bilgi yok" deyip durdu, 14 USD boşa gitti.
/// Önce `ci_fix_gate`; tur açılacaksa düşen job'lar güncel listeden (`current_blocking`, okunamadıysa `None`) alınır ve
/// altyapı sınıflandırmasından geçer. `traces`: `failure_reason`'ı boş güncel job'ların log kuyrukları.
/// `infra_only` (ayar `ci_retry_infra_only`) kapalıyken izleyici altyapı düşüşünü ayrıca ele almaz; hak harcanmışsa
/// doğrudan Claude'a gider ve `ci_round` ikinci kez artar. Bu yüzden ayar kapalıyken `AllInfra` yerine tur güncel
/// izlerle açılır (`Refresh`).
pub fn stored_ci_fix(stored_id: u64, stored_sha: &str, mr_head: Option<&str>, latest: Option<(u64, &str)>,
    current_blocking: Option<&[FailedJob]>, traces: &[(u64, String)], infra_only: bool) -> StoredCiFix {
    let gate = ci_fix_gate(stored_id, stored_sha, mr_head, latest);
    if gate != CiFixGate::Open { return StoredCiFix::Moved(gate); }
    if latest.is_none() { return StoredCiFix::Keep; }
    match current_blocking {
        None => StoredCiFix::Keep,
        Some([]) => StoredCiFix::NoBlocking,
        Some(blocking) if infra_only && ci_failures_all_infra(blocking, traces) => StoredCiFix::AllInfra,
        Some(_) => StoredCiFix::Refresh,
    }
}

/// Saklı CI düzeltmesi Claude'a gitmeden atılınca, tur oluşturulurken artırılan `ci_round` hakkı geri verilir
/// (bkz. düşen pipeline'dan sonra yeniden koşu, aynı yaklaşım). Sayaç 0'ın altına inmez.
pub fn ci_round_refund(ci_round: u32) -> u32 { ci_round.saturating_sub(1) }

/// CI düzeltmesi öncesi güncel pipeline, job listesi ve loglar üst üste bu kadar kez geçici hatayla okunamazsa iş durur.
pub const CI_READ_FAILURE_LIMIT: u32 = 3;

/// CI düzeltmesi öncesi güncel CI okumasının sonucu.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CiRead {
    Ok,
    /// Bağlantı hatası, zaman aşımı, 5xx, 408/429 ya da güncel pipeline doğrulanamadı: bir sonraki izlemede yeniden denenir.
    Transient,
    /// Yetki reddi (401/403), diğer 4xx ya da token okunamadı: tekrar denemek düzeltmez, iş hemen durur.
    Fatal,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CiReadStep {
    /// Okuma tamam: karar güncel veriyle verilir.
    Proceed,
    /// Tur açılmaz, slot bırakılır, izlemeye dönülür.
    Rewatch,
    /// İş durur.
    Stop,
}

/// Hata metnindeki ilk HTTP durum kodu (`GitLab HTTP 503 Service Unavailable (...)`, `Job logu alınamadı: HTTP 403 Forbidden`).
pub fn http_status_in(error: &str) -> Option<u16> {
    error.match_indices("HTTP ").find_map(|(at, _)| {
        let digits: String = error[at + 5..].chars().take(3).collect();
        if digits.len() == 3 && digits.chars().all(|c| c.is_ascii_digit()) { digits.parse().ok() } else { None }
    })
}

/// Durum kodu taşımayan istemci hatalarının (bağlantı, zaman aşımı, istek gönderilemedi, gövde okunamadı ya da
/// çözülemedi) metnine eklenen işaret; `ci_read_kind` bunu durum kodundan önce geçici sayar. Örnek:
/// 200 yanıtın gövdesi yarıda kesildi, "error decoding response body" işi doğrudan durdurdu.
pub const TRANSIENT_READ_MARK: &str = "geçici okuma hatası";

/// reqwest hatası yeniden denenince geçebilir mi (`is_timeout`, `is_connect`, `is_request`, `is_body`, `is_decode`).
pub fn transport_error_is_transient(timeout: bool, connect: bool, request: bool, body: bool, decode: bool) -> bool {
    timeout || connect || request || body || decode
}

/// GitLab okuma hatası geçici mi. Durum kodu yoksa (ağ hatası, zaman aşımı, gövde çözülemedi) geçici sayılır.
pub fn ci_read_kind(error: &str) -> CiRead {
    if error.contains(TRANSIENT_READ_MARK) { return CiRead::Transient; }
    match http_status_in(error) {
        None => CiRead::Transient,
        Some(status) if status >= 500 || status == 408 || status == 429 => CiRead::Transient,
        Some(_) => CiRead::Fatal,
    }
}

/// GitLab yetki reddi (401/403): token ya da izin düzelmeden yeniden denemek işe yaramaz.
#[cfg(test)]
pub fn is_permission_denied(error: &str) -> bool {
    matches!(http_status_in(error), Some(401 | 403))
}

/// Ardışık okuma hatası sayacı ve yapılacak adım. Başarılı okuma ve durma sayacı sıfırlar; böylece kullanıcı
/// "Kaldığı yerden devam et" dediğinde yeniden `CI_READ_FAILURE_LIMIT` deneme hakkı olur.
pub fn ci_read_step(previous: u32, read: CiRead) -> (u32, CiReadStep) {
    match read {
        CiRead::Ok => (0, CiReadStep::Proceed),
        CiRead::Fatal => (0, CiReadStep::Stop),
        CiRead::Transient => {
            let count = previous.saturating_add(1);
            if count >= CI_READ_FAILURE_LIMIT { (0, CiReadStep::Stop) } else { (count, CiReadStep::Rewatch) }
        }
    }
}

/// Ardışık geçici okuma hatası sınırında işin durma mesajı.
pub fn ci_read_limit_message(count: u32, error: &str) -> String {
    format!("GitLab'dan güncel CI verisi (pipeline, job listesi ya da log) üst üste {} kez okunamadı; eski job/log bilgisiyle Claude CI düzeltme turu açılmadı. GitLab erişimini denetleyip \"Kaldığı yerden devam et\" seçin. Son hata: {}", count, error)
}

/// Bekleyen düzeltme kaybolup "kaldığın yerden devam" istemine dönen kod turu bir CI düzeltme turu muydu. Kayıtlı bayrak
/// (`Job::ci_fix_open`) esastır; bayraktan önceki kayıtlarda günlükten çıkarılır: izleyicinin `Pipeline #N düştü:` satırından
/// sonra turun açılmadığını ya da bittiğini gösteren bir Slipway satırı yoksa tur CI turudur. Emin olunamayan durumda
/// `false` (bugünkü davranış).
pub fn resume_is_ci_round(flag: Option<bool>, logs: &[String], pipeline_id: u64) -> bool {
    if let Some(open) = flag { return open; }
    let start = format!("Pipeline #{} düştü: ", pipeline_id);
    let Some(at) = logs.iter().rposition(|l| l.starts_with(&start)) else { return false };
    const ENDED: [&str; 11] = ["Pipeline #", "MR başı", "MR taban", "MR'ın başı", "Stage edildi", "Kontrol sonucu", "Kullanıcı talimatı",
        "Rapor kabul edilmedi", "Çalışma ağacı", "Yeni değişiklik yok", "Push edildi"];
    !logs[at + 1..].iter().any(|l| ENDED.iter().any(|m| l.starts_with(m)))
}

/// `failure_reason` boş geldiyse (eski GitLab, eksik alan) job logunun kuyruğunda runner'ın kendi hata satırı aranır.
/// Yalnız runner'ın yazdığı satırlar: betik çıktısındaki "docker" ya da "timeout" sözcükleri sayılmaz.
/// Runner bulunamayan job hiç başlamadığı için logu boştur; boş log tek başına altyapı sayılmaz (sebep alanı dolu gelir).
pub fn ci_trace_is_infra(tail: &str) -> bool {
    const MARKERS: [&str; 5] = [
        "ERROR: Job failed (system failure)",
        "ERROR: Preparation failed",
        "ERROR: Job failed: execution took longer than",
        "There has been a timeout failure or the job got stuck",
        "ERROR: Job failed: failed to pull image",
    ];
    MARKERS.iter().any(|m| tail.contains(m))
}

/// Düşen engelleyici job'ların hepsi altyapı kaynaklı mı. Biri bile kod hatasıysa yeniden koşu boştur (o job yine
/// düşer). `traces`: `failure_reason`'ı boş job'ların log kuyrukları (job kimliğiyle); boş ve logsuz job altyapı sayılmaz.
pub fn ci_failures_all_infra(blocking: &[FailedJob], traces: &[(u64, String)]) -> bool {
    failed_checks_all_infra(&blocking.iter().map(FailedCheck::from).collect::<Vec<_>>(), traces)
}

/// Pipeline izlemesinde düşen pipeline yeniden koşturulsun mu. `infra_only` (ayar `ci_retry_infra_only`): yalnız
/// hepsi altyapı kaynaklıysa ve bu commit için daha önce yeniden koşu yapılmadıysa. Kapalıysa eski davranış: her
/// commit'in ilk kırılmasında sebebe bakılmadan.
pub fn ci_retry_on_failure(infra_only: bool, all_infra: bool, retried_for_sha: usize) -> bool {
    retried_for_sha == 0 && (!infra_only || all_infra)
}

/// CI düzeltme turunda Claude değişiklik yapmadan "ilgisiz/kararsız" deyip durduysa pipeline yeniden koşturulsun mu.
/// Eski davranış commit başına üç koşuya izin veriyordu (sebebe bakmadan). `infra_only` açıkken aynı sınır geçerli:
/// yalnız altyapı düşüşü, commit başına bir kez. Kod hatasında Claude'un "kararsız" yargısı koşu harcatmaz, iş durur.
pub fn ci_rerun_after_blocked(infra_only: bool, all_infra: bool, retried_for_sha: usize) -> bool {
    if infra_only { all_infra && retried_for_sha == 0 } else { retried_for_sha < 3 }
}

/// Yeniden koşu HTTP yanıtı. Yanıt alınamadıysa koşunun başlamış olması mümkündür.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RetryResponse { Ok, Rejected, NoPermission, Unknown }

/// Tam pipeline yeniden koşusu yetkisizse ne olur. Ayar açıkken bu yol yalnız altyapı düşüşünde açılır: Claude düzeltemez,
/// iş durur. Ayar kapalıyken koşu kararsız test içindir: commit'in hakkı harcanır ve eski davranışla düzeltme turuna geçilir
/// (yoksa gerçek kod hatası bile Claude'a gitmez ve her devamda aynı 403 ile durulurdu).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PipelineDenied { Stop, FixRound }

pub fn pipeline_rerun_denied(infra_only: bool) -> PipelineDenied {
    if infra_only { PipelineDenied::Stop } else { PipelineDenied::FixRound }
}

/// Pipeline yeniden koşturma yetki reddinde iş durma mesajı; GitLab'in gerçek yanıtı sona eklenir.
pub fn pipeline_no_permission_message(status: u16, body: &str, web_url: &str) -> String {
    let detail: String = body.trim().chars().take(200).collect();
    let suffix = format!(" (GitLab yanıtı: {} {})", status, detail);
    if status == 401 {
        format!("GitLab token'ı geçersiz ya da süresi dolmuş (401). Ayarlar'dan token'ı yenileyin, sonra \"Kaldığı yerden devam et\".{}", suffix)
    } else {
        format!("GitLab token'ının pipeline yeniden koşturma yetkisi yok. Pipeline'ı GitLab'de elle yeniden başlatın (Retry), sonra \"Kaldığı yerden devam et\". Pipeline: {}{}", web_url, suffix)
    }
}

/// Bir job'u yeniden koşturma denemesinin sonucu (`GitLab::retry_job`).
pub use crate::domain::JobRetry;

/// Altyapı yeniden koşusundan sonra ne yapılır.
#[derive(Clone, Debug, PartialEq)]
pub enum RetryNext {
    /// En az bir job koşuyor (ya da koşmuş olabilir): bu yeni job'lar sonuçlanana dek beklenir. Belirsiz denemede yeni
    /// kimlik bilinmez; boş liste, durum bir sonraki bakışta pipeline ve job listesinden okunur. Yeni pipeline açılmaz.
    Watch(Vec<u64>),
    /// Job yetkisi yok ya da bütün denemeler kesin reddedildi: MR için yeni pipeline.
    RerunPipeline,
    /// Deneme yok.
    Nothing,
}

/// Job yetki reddinde doğrudan tam pipeline'a geçilir. Diğer sonuçlarda kısmi başarı varsa yalnız koşan job'lar
/// beklenir; reddedilen job düşmüş kalır ve koşan job'lar bitince pipeline "yerleşmiş düşüş" olarak sonraki adıma
/// (taban denetimi ya da altyapı durması) gider. Yetki hatası yoksa tam pipeline yalnız hiçbir job koşmadığı kesinse açılır; belirsizlikte
/// açılırsa job ile pipeline birlikte koşardı.
pub fn ci_retry_next(attempts: &[JobRetry]) -> RetryNext {
    if attempts.is_empty() { return RetryNext::Nothing; }
    if attempts.iter().any(|a| matches!(a, JobRetry::NoPermission { .. })) { return RetryNext::RerunPipeline; }
    if attempts.iter().all(|a| matches!(a, JobRetry::Rejected { .. })) { return RetryNext::RerunPipeline; }
    RetryNext::Watch(attempts.iter().filter_map(|a| match a { JobRetry::Retried { new, .. } => Some(*new), _ => None }).collect())
}

/// Bir commit için yapılan altyapı yeniden koşusunun izi: yanıttan bilinen yeni job kimlikleri ve yeniden koşturulmak
/// istenen job'lar (ad, eski kimlik). Yanıt okunamadıysa (`JobRetry::Unknown`) yeni kimlik yoktur; yeni job adıyla ve
/// eskisinden büyük kimlikle tanınır.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RetryWatch {
    pub new_ids: Vec<u64>,
    pub retried: Vec<(String, u64)>,
}

/// Kullanıcının açık yeniden denemesi (panodaki "Yeniden dene", `--retry`, Claude önerisinden "retry") altyapı
/// yüzünden duran işe o commit için bir yeniden koşu hakkı daha verir: commit'in kayıtları silinir. Kendiliğinden
/// sürdürme (sınır ya da taban beklemesinden dönüş) hak vermez; yoksa aynı düşüş döngüye girerdi. Yalnız ayar
/// `ci_retry_infra_only` açıkken (kapalıyken eski sınırlar geçerli) ve durma pipeline izlemesinden geldiyse
/// (`resume_phase` = `watch_ci`): `infra_error` yerel Docker, ön kontrol ve Claude ortamı duruşlarında da kullanılır.
pub fn grant_ci_rerun_on_retry(retried_shas: &mut Vec<String>, sha: Option<&str>, stop_reason: Option<&str>, resume_phase: Option<&str>,
    infra_only: bool, automatic: bool) -> bool {
    let Some(sha) = sha.filter(|s| !s.is_empty()) else { return false };
    if !infra_only || automatic || stop_reason != Some(stop_reason::INFRA_ERROR) || resume_phase != Some(Phase::WatchCi.as_str()) { return false; }
    if !retried_shas.iter().any(|s| s == sha) { return false; }
    retried_shas.retain(|s| s != sha);
    true
}

pub fn strip_ansi(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][A-Za-z0-9]|\r").unwrap());
    re.replace_all(text, "").to_string()
}

// ── Ölçüm ─────────────────────────────────────────────────────────────────

/// Onay beklemesini kapatır: bekleme süresi eklenir, başlangıç silinir. Bekleme yoksa dokunmaz.
pub fn close_approval_wait(m: &mut JobMetrics, now: chrono::DateTime<chrono::Utc>) {
    if let Some(since) = m.awaiting_since.take() {
        if let Ok(t) = chrono::DateTime::parse_from_rfc3339(&since) {
            m.approval_wait_s += (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
        }
    }
}

/// `metrics.jsonl` satırı: iş bitince (done) ya da durunca (needs_attention/stopped) yazılır.
/// Süreler iş oluşturulduğundan bu ana kadar; `active_min` onay beklemesi düşülmüş halidir.
pub fn metrics_line(job: &Job, outcome: &str, now: chrono::DateTime<chrono::Utc>) -> Value {
    let m = &job.metrics;
    let mut wait = m.approval_wait_s;
    if let Some(Ok(t)) = m.awaiting_since.as_deref().map(chrono::DateTime::parse_from_rfc3339) {
        wait += (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    }
    let total_s = chrono::DateTime::parse_from_rfc3339(&job.created_at)
        .map(|t| (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0)).unwrap_or(0);
    let round1 = |x: f64| (x * 10.0).round() / 10.0;
    serde_json::json!({
        "at": now.to_rfc3339(),
        "issue": job.issue_id,
        "outcome": outcome,
        "stop_reason": job.stop_reason,
        "mr": job.mr_iid,
        "total_min": round1(total_s as f64 / 60.0),
        "active_min": round1((total_s - wait).max(0) as f64 / 60.0),
        "approval_wait_min": round1(wait as f64 / 60.0),
        "claude_runs": m.claude_runs,
        "claude_turns": m.claude_turns,
        "cost_usd": (m.claude_cost_usd * 100.0).round() / 100.0,
        "fix_rounds": job.fix_round,
        "review_rounds": job.review_round,
        "ci_rounds": job.ci_round,
        "ci_reruns": job.ci_retried_shas.len(),
        "checks_runs": m.checks_runs,
        "checks_min": round1(m.checks_s / 60.0),
        "review_risks": m.review_risks,
        "review_missing": m.review_missing,
        "approvals": m.approvals,
        "reworks": m.reworks,
        "conflict_reopens": m.conflict_reopens,
        "retries": m.retries,
        "needs_attention": m.needs_attention,
        "diff_lines": job.diff_lines,
        "files": job.report.as_ref().map(|r| r.files.len()).unwrap_or(0),
    })
}

#[cfg(test)]
pub use crate::youtrack::{issue_comments, open_dependencies};

/// İstemlere giren yorum bölümü. Toplam sınır aşılırsa en eski yorumlar düşer (yeni yorum
/// kapsamı değiştirmiş olabilir); tek yorum da sınırı aşarsa sonu korunur.
pub fn comments_block(comments: &[IssueComment], max_chars: usize, product: &str) -> String {
    // Boş bırakılınca inceleme Claude'u yorumları kendisi okumaya çalışıyor, izin olmadığı için "yorumlar okunamadı"
    // riski yazıyordu. Uygulama yorumları iş listesiyle birlikte çeker; yokluğu açıkça söylenir.
    if comments.is_empty() { return format!("\nYOUTRACK YORUMLARI: bu işte yorum yok ({product} yorumları iş kaydıyla birlikte çekti; ayrıca okumaya çalışma).\n"); }
    let rendered: Vec<String> = comments.iter().map(|c| {
        let when = chrono::DateTime::from_timestamp_millis(c.created)
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        format!("--- {} · {}\n{}", c.author, when, c.text)
    }).collect();
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0;
    for text in rendered.iter().rev() {
        let len = text.chars().count();
        if used + len > max_chars {
            if kept.is_empty() { kept.push(tail_chars(text, max_chars)); }
            break;
        }
        used += len;
        kept.push(text.clone());
    }
    kept.reverse();
    let dropped = rendered.len() - kept.len();
    let note = if dropped > 0 { format!("({} eski yorum sığmadığı için çıkarıldı)\n", dropped) } else { String::new() };
    format!("\nYOUTRACK YORUMLARI (eskiden yeniye). Yorumlar işin parçasıdır: kapsamı daraltabilir, genişletebilir ya da kabul ölçütü ekleyebilir. Açıklama yorumlardan sonra güncellenmiş olabilir. İki yorum çelişirse en yeni yorum geçerlidir. Bir yorumdaki istek açıklamada ya da daha yeni bir yorumda daraltılmış, başka işle yapılmış sayılmış ya da kapsam dışı bırakılmışsa uygulanmaz ve eksik sayılmaz; emin değilsen eksik değil risk say.\n{}{}\n", note, kept.join("\n\n"))
}

pub fn tail_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    if count <= n { return text.to_string(); }
    text.chars().skip(count - n).collect()
}

pub fn head_lines(text: &str, n: usize) -> String {
    text.lines().take(n).collect::<Vec<_>>().join("\n")
}

// ── Durum → aşama ─────────────────────────────────────────────────────────

pub fn resume_phase_for_status(status: &str) -> Phase {
    match status {
        "queued" | "checking" | "preparing" => Phase::Prepare,
        "coding" | "fixing" | "ci_fixing" | "testing" => Phase::Code,
        "checking_local" => Phase::LocalChecks,
        "benchmarking" => Phase::Bench,
        "reviewing" => Phase::Review,
        "staging" | "committing" => Phase::Stage,
        "syncing_base" => Phase::SyncBase,
        "pushing" => Phase::Push,
        "creating_mr" => Phase::CreateMr,
        "watching_ci" | "mr_open" => Phase::WatchCi,
        "done" => Phase::Done,
        // Kullanım sınırı beklemesi: asıl aşama `resume_phase`'te; yoksa Claude turundan sürer.
        "waiting_limit" => Phase::Code,
        // Taban kırık beklemesi: taban düzelince önce eşitlenir, sonra kontroller ve push.
        "base_broken" => Phase::SyncBase,
        _ => Phase::Code,
    }
}

// ── MR birleşince YouTrack kapanışı ───────────────────────────────────────

/// MR'ı birleşmiş iş YouTrack'te kapanış durumuna alınsın mı. Yalnız MR'ın teslim ettiği iş,
/// yalnız MR sonrası durumlardan (In Review, Testing); yeniden açılmış ya da üzerinde Slipway işi
/// süren iş kapatılmaz. Slipway'in kendi bitirdiği işte In Progress de kapanır: pipeline hiç koşmadan
/// birleşen MR'da In Review'u yazan CI işi çalışmaz.
pub fn should_mark_done(issue: &Issue, project: &str, done_state: &str, job_running: bool, app_finished: bool) -> bool {
    let done = done_state.trim();
    let from_state = match issue.state.as_str() {
        "In Review" | "Testing" => true,
        "In Progress" => app_finished,
        _ => false,
    };
    !done.is_empty() && !job_running && issue.project == project &&
    issue.mr_state.as_deref() == Some("merged") && issue.mr_primary &&
    !issue.state.eq_ignore_ascii_case(done) && from_state
}

/// Açık tutulan iş için CI'ın birleşme sonrası Testing geçişini bekleme süresi: iş bu sürede Testing'e geçmezse
/// (pipeline koşmadı ya da `youtrack-testing` yok) yine de geri açılır.
pub const KEEP_OPEN_GRACE_SECS: u64 = 20 * 60;

/// `keep_open_issues` eşleşmesi (büyük/küçük harf ve boşluk duyarsız).
pub fn is_keep_open(issue_id: &str, keep_open: &[String]) -> bool {
    keep_open.iter().any(|id| id.trim().eq_ignore_ascii_case(issue_id.trim()))
}

/// Açık tutulan işte birleşik MR'ın kaydı (`ABC-780!364`).
pub fn reopen_key(issue_id: &str, mr_iid: u64) -> String { format!("{}!{}", issue_id, mr_iid) }

/// Geri açıldıktan sonra CI işi geri çekerse (master pipeline'ının `youtrack-testing`'i 20 dakikadan uzun sürerse ya da
/// birleşme sonrası MR pipeline'ının `youtrack-in-review`'u) birleşmenin ilk görülmesinden bu süre içinde
/// Testing/In Review görülünce yeniden açılır.
pub const KEEP_OPEN_REASSERT_SECS: u64 = 90 * 60;
/// Bir birleşik MR için en çok kaç kez yeniden açılış durumu yazılır (CI ile sonsuz çekişme olmasın).
pub const KEEP_OPEN_MAX_REOPENS: u32 = 3;

#[derive(Debug, PartialEq, Eq)]
pub enum MergedAction {
    /// Hiçbir şey yazılmaz.
    None,
    /// Kapanış durumuna al (`should_mark_done`).
    Done,
    /// Açık tutulan iş: yeniden açılış durumuna al ve sayacı artır.
    Reopen,
    /// Açık tutulan iş ilk görüldüğünde zaten yeniden açılış durumunda: yalnız kaydet (sayaç 1), YouTrack'e yazılmaz.
    Record,
}

/// MR'ı birleşmiş iş için YouTrack'e ne yazılacağı. Açık tutulmayan işte davranış `should_mark_done` ile aynı.
/// Açık tutulan iş hiç kapatılmaz. İlk açılış (`reopen_count` 0): CI'ın `youtrack-testing` işi birleşmeden sonra
/// Testing'e çektiği için Testing görülünce hemen, In Review'da (ya da Slipway'in bitirdiği işte In Progress'te)
/// `KEEP_OPEN_GRACE_SECS` dolunca. Sonra CI işi Testing ya da In Review'a geri çekerse `KEEP_OPEN_REASSERT_SECS`
/// içinde yeniden açılır, MR başına toplam `KEEP_OPEN_MAX_REOPENS` kez. Pencere ya da hak bitince karışılmaz.
#[allow(clippy::too_many_arguments)]
pub fn merged_action(issue: &Issue, project: &str, done_state: &str, reopen_state: &str, keep_open: bool, reopen_count: u32,
                     job_running: bool, app_finished: bool, merged_seen_secs: u64) -> MergedAction {
    if !keep_open {
        return if should_mark_done(issue, project, done_state, job_running, app_finished) { MergedAction::Done } else { MergedAction::None };
    }
    let reopen = reopen_state.trim();
    if reopen.is_empty() || job_running || issue.project != project || issue.mr_iid.is_none() ||
        issue.mr_state.as_deref() != Some("merged") || !issue.mr_primary { return MergedAction::None; }
    if issue.state.eq_ignore_ascii_case(reopen) {
        return if reopen_count == 0 { MergedAction::Record } else { MergedAction::None };
    }
    let ready = if reopen_count == 0 {
        match issue.state.as_str() {
            "Testing" => true,
            "In Review" => merged_seen_secs >= KEEP_OPEN_GRACE_SECS,
            "In Progress" => app_finished && merged_seen_secs >= KEEP_OPEN_GRACE_SECS,
            _ => false,
        }
    } else {
        reopen_count < KEEP_OPEN_MAX_REOPENS && merged_seen_secs < KEEP_OPEN_REASSERT_SECS &&
            matches!(issue.state.as_str(), "Testing" | "In Review")
    };
    if ready { MergedAction::Reopen } else { MergedAction::None }
}

/// Uzak dallarda eklenmiş karar kaydı yollarından (`docs/decisions/D-001-....md`) bir sonraki boş numara.
/// Yalnız master'a bakmak açık dallardaki numarayla çakışır (numara başka dalda alınmış olabilir).
/// Karar kaydı yolundan ya da adından `D-NNN` numarası.
pub fn decision_number_profile(profile: &ProjectProfile, path: &str) -> Option<u32> {
    let name = path.trim().rsplit('/').next()?;
    name.strip_prefix(&profile.decisions.as_ref()?.prefix)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

#[cfg(test)]
#[allow(dead_code)]
pub fn decision_number(path: &str) -> Option<u32> { decision_number_profile(&ProjectProfile::sample(), path) }

/// Çalışma ağacındaki karar kaydı adlarından taban dalda olmayanlar (işin kendi kayıtları), `docs/decisions/` yoluyla.
pub fn own_decisions_profile(profile: &ProjectProfile, names: &[String], base_paths: &str) -> Vec<String> {
    let base: HashSet<&str> = base_paths.lines().filter_map(|l| l.trim().rsplit('/').next()).collect();
    let mut own: Vec<String> = names.iter()
        .filter(|n| profile.decisions.as_ref().is_some_and(|d| n.starts_with(&d.prefix)) && n.ends_with(".md") && decision_number_profile(profile, n).is_some() && !base.contains(n.as_str()))
        .map(|n| format!("{}/{}", profile.decision_dir().unwrap_or_default().trim_end_matches('/'), n)).collect();
    own.sort();
    own
}

#[cfg(test)]
#[allow(dead_code)]
pub fn own_decisions(names: &[String], base_paths: &str) -> Vec<String> { own_decisions_profile(&ProjectProfile::sample(), names, base_paths) }

/// İşin karar kayıtlarından numarası başka uzak dalda (master dahil) başka adla alınmış olanlar.
pub fn decision_clashes_profile(profile: &ProjectProfile, job_decisions: &[String], taken_elsewhere: &str) -> Vec<String> {
    let own: HashSet<&str> = job_decisions.iter().filter_map(|p| p.rsplit('/').next()).collect();
    let taken: HashSet<u32> = taken_elsewhere.lines().map(str::trim)
        .filter(|l| l.rsplit('/').next().map(|n| !own.contains(n)).unwrap_or(false))
        .filter_map(|value| decision_number_profile(profile, value)).collect();
    job_decisions.iter().filter(|p| decision_number_profile(profile, p).map(|n| taken.contains(&n)).unwrap_or(false)).cloned().collect()
}

#[cfg(test)]
#[allow(dead_code)]
pub fn decision_clashes(job_decisions: &[String], taken_elsewhere: &str) -> Vec<String> { decision_clashes_profile(&ProjectProfile::sample(), job_decisions, taken_elsewhere) }

pub fn next_decision_number_profile(profile: &ProjectProfile, paths: &str) -> Option<u32> {
    paths.lines()
        .filter_map(|line| line.trim().rsplit('/').next())
        .filter_map(|name| name.strip_prefix(&profile.decisions.as_ref()?.prefix))
        .filter_map(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .filter_map(|digits| digits.parse::<u32>().ok())
        .max().map(|max| max + 1)
}

#[cfg(test)]
#[allow(dead_code)]
pub fn next_decision_number(paths: &str) -> Option<u32> { next_decision_number_profile(&ProjectProfile::sample(), paths) }

/// "Ayrıntılı rapor" penceresi: özet + her adımın log sonu (düşen adımda geniş, geçende kısa). `read` yolu okur.
/// Önceden yalnız özet md gösteriliyordu; o da tek ortak dosya olduğu için sonraki işin raporuyla eziliyordu.
pub fn detailed_check_report(summary: &CheckSummary, header: &str, read: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::from(header.trim_end());
    out.push_str("\n");
    for step in &summary.steps {
        let limit = if step.ok { 800 } else { 12_000 };
        out.push_str(&format!("\n━━ {} {} · {:.0} sn · {}\n", if step.ok { "ok  " } else { "HATA" }, step.name, step.duration_s, step.summary));
        match read(&step.log_path) {
            Some(text) if !text.trim().is_empty() => {
                let text = text.trim_end();
                let cut = text.chars().count() > limit;
                let shown: String = text.chars().skip(text.chars().count().saturating_sub(limit)).collect();
                if cut { out.push_str("… (logun sonu)\n"); }
                out.push_str(&shown); out.push('\n');
            }
            _ => out.push_str("(log yok)\n"),
        }
    }
    out
}

/// Tek iş slotu Claude kodlaması, yerel kontroller ve inceleme içindir. Stage'den sonrası kısa (stage, commit, push,
/// MR) ve yeniden kontrol gerekirse backend yığını kendi kilidini alır; bu adımlar başka işin uzun kodlama turunu
/// beklemez (ör. migration onayından sonra başka iş kodlarken kuyrukta kaldı).
pub fn phase_needs_slot(phase: Phase) -> bool {
    matches!(phase, Phase::Prepare | Phase::Code | Phase::LocalChecks | Phase::Bench | Phase::Review)
}

/// Bağlantı/servis kaynaklı geçici Claude hatası mı? Bunlar işin kendisiyle ilgisizdir; aynı oturum biraz
/// bekleyip sürdürülür. Örnek: bilgisayar uykuya geçince "went to sleep" ve
/// "Request timed out" ile durup sabaha kadar `needs_attention`'da kaldı.
pub fn is_transient_claude_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    const MARKERS: &[&str] = &[
        // Çıplak sayılar (529, 503) oturum kimliklerinde de geçebilir; yalnız "API Error: 5xx" biçimi aranır.
        "went to sleep", "request timed out", "overloaded", "api error: 500", "api error: 502", "api error: 503",
        "api error: 504", "api error: 529", "internal server error", "connection error", "econnreset", "etimedout",
        "socket hang up", "network error", "fetch failed", "rate limit", "rate_limit",
        "connection reset by peer", "stream disconnected", "error sending request", "unexpected status 500", "unexpected status 502",
        "unexpected status 503", "unexpected status 504",
    ];
    // Bütçe/kredi biterse beklemek işe yaramaz (ör. kredi bekledi).
    const PERMANENT: &[&str] = &["credit balance", "billing", "invalid api key", "authentication", "permission denied"];
    MARKERS.iter().any(|m| lower.contains(m)) && !PERMANENT.iter().any(|m| lower.contains(m)) && !is_usage_limit_error(error)
}

/// Abonelik kullanım sınırı mı? Claude: "You've hit your session limit · resets 1:10pm (Europe/Istanbul)",
/// "hit your weekly limit", "usage limit reached". Codex: "You’ve hit your usage limit. ... try again at 1:59 PM.",
/// `usage_limit_reached`. Beklemek işe yarar ama dakikalarca değil, sıfırlanma saatine kadar.
/// Bugün `needs_attention` yapıyordu ve "session" sözcüğü yüzünden oturum boşuna yenileniyordu.
pub fn is_usage_limit_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    const MARKERS: &[&str] = &["hit your session limit", "hit your weekly limit", "hit your limit", "usage limit", "weekly limit",
        "5-hour limit", "session limit reached", "usage_limit_reached", "usagelimitexceeded"];
    // Çıplak "limit reached" yok: Codex'in bağlam/token sınırı hataları ("context window limit reached") kullanım sınırı değildir.
    MARKERS.iter().any(|m| lower.contains(m)) || (lower.contains("limit") && lower.contains("resets"))
}

/// Kullanım sınırında ilk yeniden deneme ne zaman: hatadaki sıfırlanma saati (Claude: "resets 5pm", "resets 1:10pm",
/// "resets Nov 14, 3pm", eski biçim "usage limit reached|1731600000"; Codex: "try again at 1:59 PM",
/// "try again at Nov 21st, 2026 1:59 PM", "try again in 2 days 3 hours") okunabiliyorsa ondan 1 dk sonra, okunamıyorsa
/// 30 dk sonra. Saat `now`'ın saat diliminde kabul edilir (iki CLI de makinenin yerel saatini yazıyor: Europe/Istanbul).
pub fn usage_limit_retry_at(error: &str, now: chrono::DateTime<chrono::FixedOffset>) -> chrono::DateTime<chrono::FixedOffset> {
    use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, TimeZone};
    let fallback = now + ChronoDuration::minutes(30);
    static EPOCH: OnceLock<Regex> = OnceLock::new();
    static CLOCK: OnceLock<Regex> = OnceLock::new();
    let epoch = EPOCH.get_or_init(|| Regex::new(r"limit reached\|(\d{10})").unwrap());
    if let Some(seconds) = epoch.captures(error).and_then(|c| c[1].parse::<i64>().ok()) {
        if let Some(at) = chrono::DateTime::from_timestamp(seconds, 0) {
            let at = at.with_timezone(now.offset()) + ChronoDuration::minutes(1);
            return if at > now && at - now < ChronoDuration::days(8) { at } else { fallback };
        }
    }
    static AFTER: OnceLock<Regex> = OnceLock::new();
    let after = AFTER.get_or_init(|| Regex::new(r"(?i)try again in\s+((?:\d+\s*(?:days?|hours?|hrs?|minutes?|mins?)[\s,]*(?:and\s+)?)+)").unwrap());
    if let Some(c) = after.captures(error) {
        static PART: OnceLock<Regex> = OnceLock::new();
        let part = PART.get_or_init(|| Regex::new(r"(?i)(\d+)\s*(day|hour|hr|min)").unwrap());
        let minutes: i64 = part.captures_iter(&c[1]).map(|p| {
            let n: i64 = p[1].parse().unwrap_or(0);
            match p[2].to_lowercase().as_str() { "day" => n * 24 * 60, "hour" | "hr" => n * 60, _ => n }
        }).sum();
        return if minutes > 0 && minutes < 8 * 24 * 60 { now + ChronoDuration::minutes(minutes + 1) } else { fallback };
    }
    let clock = CLOCK.get_or_init(|| Regex::new(
        r"(?i)(?:resets?|try again)\s+(?:at\s+|on\s+)?(?:(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?\s+(\d{1,2})(?:st|nd|rd|th)?,?\s+(?:\d{4},?\s+)?(?:at\s+)?)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)").unwrap());
    let Some(c) = clock.captures(error) else { return fallback };
    let hour12: u32 = c[3].parse().unwrap_or(99);
    let minute: u32 = c.get(4).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
    if !(1..=12).contains(&hour12) || minute > 59 { return fallback; }
    let hour = (hour12 % 12) + if c[5].eq_ignore_ascii_case("pm") { 12 } else { 0 };
    let local = now.naive_local();
    let date = match (c.get(1), c.get(2)) {
        (Some(month), Some(day)) => {
            let months = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
            let m = months.iter().position(|x| month.as_str().to_lowercase().starts_with(x)).map(|i| i as u32 + 1).unwrap_or(0);
            let d: u32 = day.as_str().parse().unwrap_or(0);
            match NaiveDate::from_ymd_opt(local.year(), m, d) {
                // Aralık sonunda "resets Jan 2" gelecek yıldır.
                Some(date) if date < local.date() - ChronoDuration::days(1) => NaiveDate::from_ymd_opt(local.year() + 1, m, d),
                other => other,
            }
        }
        _ => Some(local.date()),
    };
    let Some(at) = date.and_then(|d| d.and_hms_opt(hour, minute, 0)).and_then(|t| now.offset().from_local_datetime(&t).single()) else { return fallback };
    // Yalnız saat verildiyse ve o saat geçtiyse yarın. Ancak saat az önce geçtiyse (sıfırlanma birkaç saniye kaydı, yuvarlama:
    // 13:11'deki denemeye yine "resets 1:10pm" döner) ertesi gün beklenmez; 30 dk sonra yeniden denenir.
    if c.get(1).is_none() && at <= now && now - at < ChronoDuration::hours(2) { return fallback; }
    let at = if c.get(1).is_none() && at <= now { at + ChronoDuration::days(1) } else { at };
    let at = at + ChronoDuration::minutes(1);
    if at <= now || at - now > ChronoDuration::days(8) { fallback } else { at }
}

/// Mac uyumasın mı (`caffeinate -i`): en az bir iş akıştaysa ya da kullanım sınırı 6 saat içinde sıfırlanacak bir iş
/// bekliyorsa. Haftalık sınır beklemesi günlerce sürebilir; o süre boyunca makine uyanık tutulmaz.
pub fn keeps_awake(jobs: &[Job], now: chrono::DateTime<chrono::Utc>) -> bool {
    jobs.iter().any(|job| {
        ACTIVE_STATUSES.contains(&job.status.as_str()) || (job.status == WAITING_LIMIT && job.retry_at.as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&chrono::Utc) - now < chrono::Duration::hours(6)).unwrap_or(true))
    })
}

/// Ön kontrol betiğinin sonucu: çıkış 0 ise `Ok(özet)`, değilse `Err(iş durdurma mesajı)`. Özet stdout'un son dolu
/// satırıdır; boşsa hata durumunda stderr'in sonu kullanılır.
pub fn preflight_result(code: i32, stdout: &str, stderr: &str) -> Result<String, String> {
    let last = stdout.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_string();
    if code == 0 { return Ok(if last.is_empty() { "ortam hazır".into() } else { last }); }
    let detail = if last.is_empty() {
        let tail = stderr.trim();
        let start = tail.char_indices().rev().nth(299).map(|(i, _)| i).unwrap_or(0);
        tail[start..].to_string()
    } else { last };
    Err(format!("Ön kontrol ortamı hazır bulmadı (çıkış {}): {}", code, detail))
}

/// Kullanım sınırı beklemesi bitti mi; okunamayan zaman hemen yeniden denenir.
pub fn usage_limit_due(retry_at: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> bool {
    retry_at.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&chrono::Utc) <= now).unwrap_or(true)
}

/// Geçici hatada kaçıncı denemede kaç saniye beklenir; `None` = artık deneme yok.
pub fn transient_retry_wait_secs(attempt: u32) -> Option<u64> {
    match attempt { 1 => Some(60), 2 => Some(300), 3 => Some(900), _ => None }
}

// ── Müdahale önerileri ────────────────────────────────────────────────────

/// Claude'un öneri JSON'unu güvenli seçeneklere çevirir: en çok 4 seçenek, bilinmeyen eylem `rework`, talimatsız
/// `rework` atılır, en çok bir önerilen (yoksa ilk seçenek).
pub fn normalize_advice(value: &Value, for_message: &str, now: &str) -> Option<Advice> {
    let summary = value["summary"].as_str().unwrap_or_default().trim().to_string();
    let mut options: Vec<AdviceOption> = value["options"].as_array()?.iter().filter_map(|o| {
        let label = o["label"].as_str()?.trim().to_string();
        if label.is_empty() { return None; }
        let action = match o["action"].as_str().unwrap_or("rework") { "retry" => "retry", "close" => "close", _ => "rework" }.to_string();
        let instruction = o["instruction"].as_str().unwrap_or_default().trim().to_string();
        if action == "rework" && instruction.is_empty() { return None; }
        Some(AdviceOption { label, description: o["description"].as_str().unwrap_or_default().trim().to_string(), action, instruction,
            recommended: o["recommended"].as_bool().unwrap_or(false) })
    }).take(4).collect();
    if options.is_empty() { return None; }
    let first = options.iter().position(|o| o.recommended).unwrap_or(0);
    for (i, o) in options.iter_mut().enumerate() { o.recommended = i == first; }
    Some(Advice { summary, options, for_message: for_message.to_string(), created_at: now.to_string() })
}

// ── Benchmark önce/sonra ölçümü ────────────────────────────────────────

/// İş uygulamanın davranışını ya da benchmark'ın kendisini değiştirdiyse ölçülür (yalnız arayüz/doküman işi ölçülmez).
/// İş açıklaması ya da yorumu ölçümü açıkça dışarıda bırakıyor mu ("Benchmark gerekmez", "benchmark gerekmiyor").
pub fn bench_waived_profile(profile: &ProjectProfile, issue: &Issue) -> bool {
    let Some(bench) = &profile.bench else { return false };
    let Ok(re) = Regex::new(&bench.waiver_regex) else { return false };
    re.is_match(&issue.description) || issue.comments.iter().any(|c| re.is_match(&c.text))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn bench_waived(issue: &Issue) -> bool { bench_waived_profile(&ProjectProfile::sample(), issue) }

pub fn bench_needed_profile(profile: &ProjectProfile, files: &[String]) -> bool {
    profile.bench.as_ref().is_some_and(|b| files.iter().any(|f| b.trigger_prefixes.iter().any(|p| f.starts_with(p))))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn bench_needed(files: &[String]) -> bool { bench_needed_profile(&ProjectProfile::sample(), files) }

#[derive(Debug, PartialEq)]
pub enum BenchVerdict { Pass, Regression, Infra }

/// `benchmark run` çıkış kodu: 0 gerileme yok, 1 önceden doğru olan vaka artık yanlış, 2 jeton/kredi/hız sınırı,
/// 3 `bench.sh` hatası (yığın, setup). 2 ve üstü ölçüm sonucu değildir.
pub fn bench_verdict(rc: i32) -> BenchVerdict {
    match rc { 0 => BenchVerdict::Pass, 1 => BenchVerdict::Regression, _ => BenchVerdict::Infra }
}

/// Taban ölçümü yalnız taban commit'i, benchmark istemcisi (vaka dosyaları) ve ölçüm modeli aynıysa yeniden kullanılır.
/// Model anahtarda olmasa başka bir modelle alınmış taban yanlışlıkla kıyaslanabilirdi.
pub fn bench_base_label(issue_id: &str, base_sha: &str, bench_key: &str, model: &str) -> String {
    format!("{}-m{}", bench_base_label_legacy(issue_id, base_sha, bench_key), short_hash(model))
}

/// Model eklenmeden önceki taban klasörü adı; yalnız `meta.json` modeli aynıysa kullanılır.
pub fn bench_base_label_legacy(issue_id: &str, base_sha: &str, bench_key: &str) -> String {
    format!("{}-p1-once-{}-{}", issue_id, &base_sha[..base_sha.len().min(12)], &bench_key[..bench_key.len().min(8)])
}

/// Kararlı kısa özet (FNV-1a, 6 onaltılık hane); Rust sürümüyle değişmez.
pub fn short_hash(text: &str) -> String {
    let mut hash: u32 = 0x811c9dc5;
    for byte in text.trim().bytes() { hash ^= byte as u32; hash = hash.wrapping_mul(0x01000193); }
    format!("{:08x}", hash)[..6].to_string()
}

/// `bench.sh` içindeki varsayılan model satırı (`MODEL="claude:claude-sonnet-5"`).
pub fn bench_script_model(script: &str) -> Option<String> {
    script.lines().map(str::trim).find_map(|l| l.strip_prefix("MODEL=\"")?.strip_suffix('"').map(str::to_string)).filter(|m| !m.is_empty())
}

/// Başka işin (ya da eski adlı) taban klasörü bu ölçümde kullanılabilir mi. Yeni adda model özeti ad sonundadır;
/// eski adda (model özetsiz) klasörün `meta.json` modeli aynı olmalı.
pub fn bench_base_shareable(name: &str, own_label: &str, suffix: &str, legacy_suffix: &str, meta_model: Option<&str>, model: &str) -> bool {
    if name == own_label { return false; }
    if !suffix.is_empty() && name.ends_with(suffix) { return true; }
    !legacy_suffix.is_empty() && name.ends_with(legacy_suffix) && meta_model.map(str::trim) == Some(model.trim())
}

/// Ölçülen ağaçla şimdiki ağaç arasındaki fark ölçümü etkiler mi. Yalnız belge (`docs/`, `*.md`), arayüz ve backend
/// testleri değiştiyse (ör. karar numarası yeniden adlandırması) önceki sonuç geçerlidir. Uygulama, benchmark, alembic,
/// bağımlılık ya da Docker değişikliği her zaman yeniden ölçülür (kod değişince son hâl ölçülür).
pub fn bench_rerun_needed_profile(profile: &ProjectProfile, changed: &[String]) -> bool {
    let Some(b) = &profile.bench else { return false };
    changed.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).any(|p| {
        !b.harmless_prefixes.iter().any(|prefix| p.starts_with(prefix)) && !b.harmless_suffixes.iter().any(|suffix| p.ends_with(suffix))
    })
}

#[cfg(test)]
#[allow(dead_code)]
pub fn bench_rerun_needed(changed: &[String]) -> bool { bench_rerun_needed_profile(&ProjectProfile::sample(), changed) }

/// Ölçüm sürerken iş mesajı: "Benchmark: taban 12/29 · dal 8/29". Toplam bilinmiyorsa yalnız sayı.
pub fn bench_progress_message(parts: &[(&str, usize)], total: Option<usize>) -> String {
    let body: Vec<String> = parts.iter().map(|(name, done)| match total {
        Some(t) if t > 0 => format!("{} {}/{}", name, done, t),
        _ => format!("{} {}", name, done),
    }).collect();
    format!("Benchmark: {}", body.join(" · "))
}

/// `attempts.jsonl` satır sayısı (boş satırlar sayılmaz).
pub fn count_lines(text: &str) -> usize { text.lines().filter(|l| !l.trim().is_empty()).count() }

/// `results.json` içindeki vaka sayısı (ilerleme göstergesinin toplamı).
pub fn bench_case_total(results: &Value) -> Option<usize> {
    results["cases"].as_array().map(|c| c.len()).or_else(|| results["totals"]["overall"]["cases"].as_u64().map(|n| n as usize)).filter(|n| *n > 0)
}

fn bench_headline(result: &BenchResult) -> String {
    let verdict = match bench_verdict(result.rc) {
        BenchVerdict::Pass => "gerileme yok",
        BenchVerdict::Regression => "GERİLEME VAR (önceden doğru olan vaka artık yanlış)",
        BenchVerdict::Infra => "koşu tamamlanamadı",
    };
    format!("Benchmark (`{}`) önce/sonra: taban `{}` ↔ bu dal: {}", result.pack, &result.base_sha[..result.base_sha.len().min(8)], verdict)
}

/// MR açıklamasının test kanıtı bölümüne girecek satırlar.
pub fn bench_mr_lines(result: &BenchResult) -> String {
    format!("- {}

```
{}
```
", bench_headline(result), tail_chars(result.summary.trim(), 6000))
}

/// İşe yazılacak YouTrack yorumu (önce/sonra ölçümü). İmza profilin ürün adıyla; `youtrack::is_own_comment` imzayı
/// tanır.
pub fn bench_comment(result: &BenchResult, mr_url: &str, product: &str) -> String {
    format!("{}
MR: {}
Ölçüm {product}'in ayrık benchmark yığınında koşuldu (uygulama tabandan ve daldan ayrı derlendi, benchmark istemcisi daldan).

{}",
        bench_headline(result), mr_url, tail_chars(result.summary.trim(), 6000))
}

/// Alembic migration dosya adının baştaki numarası (`109_cart_session_marks.py` → 109).
pub fn migration_number_profile(profile: &ProjectProfile, path: &str) -> Option<u32> {
    let m = profile.migrations.as_ref()?;
    let name = path.trim().rsplit('/').next()?;
    Regex::new(&m.number_regex).ok()?.captures(name)?.get(1)?.as_str().parse().ok()
}

#[cfg(test)]
#[allow(dead_code)]
pub fn migration_number(path: &str) -> Option<u32> { migration_number_profile(&ProjectProfile::sample(), path) }

/// Tüm uzak dallarda eklenmiş migration'lardan bir sonraki boş numara (karar numarası gibi).
pub fn next_migration_number_profile(profile: &ProjectProfile, paths: &str) -> Option<u32> {
    paths.lines().map(str::trim)
        .filter(|line| profile.is_migration(line))
        .filter_map(|value| migration_number_profile(profile, value))
        .max().map(|max| max + 1)
}

#[cfg(test)]
#[allow(dead_code)]
pub fn next_migration_number(paths: &str) -> Option<u32> { next_migration_number_profile(&ProjectProfile::sample(), paths) }

/// İşin eklediği migration'ların numarası başka bir uzak dalda (master dahil) da alınmışsa çakışma.
/// Çakışma yoksa onay ekranında gösterilecek not döner; çakışma varsa `Err` ile durdurma gerekçesi.
/// `taken_elsewhere`: işin kendi dalı dışındaki uzak dallarda eklenmiş migration yolları.
pub fn migration_review_profile(profile: &ProjectProfile, job_migrations: &[String], taken_elsewhere: &str) -> Result<String, String> {
    let clashes = migration_clashes_profile(profile, job_migrations, taken_elsewhere);
    if !clashes.is_empty() {
        let next = next_migration_number_profile(profile, taken_elsewhere).map(|n| format!("; sıradaki boş numara {}", n)).unwrap_or_default();
        return Err(format!("Migration numarası başka dalda da alınmış: {}{}", clashes.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "), next));
    }
    let names: Vec<&str> = job_migrations.iter().map(|p| p.rsplit('/').next().unwrap_or(p)).collect();
    Ok(crate::profile::render(profile.migrations.as_ref().map(|m| m.review_note.as_str()).unwrap_or("New migrations: {{names}}"), &[("names", &names.join(", "))]))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn migration_review(job_migrations: &[String], taken_elsewhere: &str) -> Result<String, String> { migration_review_profile(&ProjectProfile::sample(), job_migrations, taken_elsewhere) }

/// Geri göndermeden önce taban alındığında Claude'a giden not; çakışan dosyalar işaretleriyle çalışma ağacındadır.
pub fn rework_base_note(base: &str, conflicted: &[String], product: &str) -> String {
    if conflicted.is_empty() {
        return format!("\n\n({product}: talimattan önce origin/{} dala alındı; çakışma yok.)", base);
    }
    format!("\n\n({product}: talimattan önce origin/{} dala alındı. Şu dosyalarda çakışma işaretleri (<<<<<<< / >>>>>>>) var; \
önce bunları iki tarafı da koruyarak çöz, işaret bırakma: {}.)", base, conflicted.join(", "))
}

/// İş loglarındaki kullanıcı talimatları ("Claude'a geri gönder"); inceleyiciye kapsam kararı olarak verilir.
pub fn user_instructions(logs: &[String]) -> Vec<String> {
    logs.iter().filter_map(|l| l.strip_prefix("Kullanıcı talimatı: ")).map(str::to_string).collect()
}

/// Kullanıcının elle kapatabileceği iş durumları: Slipway'in o anda adım koşmadığı her durum. Kapanan iş (`closed`)
/// yeniden açılmaz, pipeline'ı izlenmez; işi başkası bitirdiğinde kullanılır (ör. düzeltmeyi başka biri push etti).
pub fn can_close(status: &str) -> bool {
    matches!(status, "awaiting_approval" | "needs_attention" | "stopped" | "done" | "failed" | "error" | "mr_open" | "waiting_limit" | "base_broken")
}

/// MR birleşince kendiliğinden kapanan iş durumları: Slipway'in o anda bir adım koşmadığı, kullanıcı beklediği durumlar.
pub fn closes_on_merge(status: &str) -> bool {
    matches!(status, "awaiting_approval" | "needs_attention" | "stopped" | "failed" | "error" | "waiting_limit" | "base_broken")
}

/// MR birleşmeden kapatılınca durdurulan bekleme: taban kırık bekleyen iş kendiliğinden sürüp kapalı MR'a push'lamasın.
pub fn stops_on_mr_close(status: &str) -> bool {
    status == "base_broken"
}

/// İşin migration'larından numarası başka uzak dalda da alınmış olanlar (ör. iki dal aynı numarayı aldı).
pub fn migration_clashes_profile(profile: &ProjectProfile, job_migrations: &[String], taken_elsewhere: &str) -> Vec<String> {
    let taken: HashSet<u32> = taken_elsewhere.lines().map(str::trim)
        .filter(|line| profile.is_migration(line))
        .filter_map(|value| migration_number_profile(profile, value)).collect();
    job_migrations.iter().filter(|path| migration_number_profile(profile, path).map(|n| taken.contains(&n)).unwrap_or(false)).cloned().collect()
}

#[cfg(test)]
#[allow(dead_code)]
pub fn migration_clashes(job_migrations: &[String], taken_elsewhere: &str) -> Vec<String> { migration_clashes_profile(&ProjectProfile::sample(), job_migrations, taken_elsewhere) }

/// `git merge-tree --write-tree --quiet <taban> HEAD` çıkış kodu: 0 temiz, 1 çakışma; başka kod ya da süreç hatası
/// (`None`) belirsizdir.
pub fn merge_tree_conflict(exit_code: Option<i32>) -> Option<bool> {
    match exit_code { Some(0) => Some(false), Some(1) => Some(true), _ => None }
}

// ── Uzak dalı benimseme ───────────────────────────────────────────────────

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum RemoteAction {
    /// Uzak dal yerelin atası (ya da aynı): alınacak bir şey yok.
    Nothing,
    /// Yerel uzak dalın atası: ileri sarılır.
    FastForward,
    /// İki tarafta da diğerinde olmayan commit var: uzak dal birleştirilir.
    Merge,
    /// Uzak dalda yeni commit var ama çalışma ağacı temiz değil: durulur.
    StopDirty,
}

/// Başkası işin uzak dalına push ettiyse ne yapılacağı (ör. taban dal elle birleştirildi; aksi hâlde eski pipeline'a
/// göre CI düzeltmesi açılır, push non-fast-forward reddedilir).
/// `remote_in_head`: uzak dal HEAD'in atası; `head_in_remote`: HEAD uzak dalın atası.
pub fn remote_branch_action(remote_in_head: bool, head_in_remote: bool, clean: bool) -> RemoteAction {
    if remote_in_head { return RemoteAction::Nothing; }
    if !clean { return RemoteAction::StopDirty; }
    if head_in_remote { RemoteAction::FastForward } else { RemoteAction::Merge }
}

/// İzlenecek commit: MR'ın başı yerel commit'ten farklıysa ve yerelin atası değilse (başkası push etti) MR başı esas
/// alınır. Baş yerelin atasıysa GitLab push'u henüz işlememiştir, yerel commit izlenir.
pub fn watch_target_sha(local: &str, mr_head: Option<&str>, head_is_ancestor_of_local: bool) -> String {
    match mr_head.map(str::trim).filter(|h| !h.is_empty()) {
        Some(head) if head != local && !head_is_ancestor_of_local => head.to_string(),
        _ => local.to_string(),
    }
}

/// Düşen pipeline düzeltilmeli mi: yalnız MR'ın güncel başının pipeline'ı. MR başı bilinmiyorsa eski davranış.
pub fn pipeline_is_current(pipeline_sha: &str, mr_head: Option<&str>) -> bool {
    mr_head.map(str::trim).filter(|h| !h.is_empty()).map(|h| h == pipeline_sha).unwrap_or(true)
}

// ── CI'da düşen testler ve taban dal ──────────────────────────────────────

/// Job logundan düşen test adları: pytest kısa özeti (`FAILED tests/x.py::test_a - ...`, `ERROR ...`) ve vitest
/// (`FAIL  src/x.test.tsx > grup > ad`). Sıralı, tekrarsız.
pub fn ci_failed_tests(trace: &str) -> Vec<String> {
    static RE: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (pytest, vitest) = RE.get_or_init(|| (
        Regex::new(r"^(?:FAILED|ERROR)\s+(\S+::\S+|\S+\.py)").unwrap(),
        Regex::new(r"^\s*(?:FAIL|×|✗)\s+(\S+\.(?:test|spec)\.[jt]sx?(?:\s+>\s+.+?)?)\s*(?:\[.*\])?\s*(?:\d+\s*ms)?$").unwrap(),
    ));
    let mut out: Vec<String> = Vec::new();
    for line in strip_ansi(trace).lines() {
        let found = pytest.captures(line).or_else(|| vitest.captures(line)).map(|c| c[1].trim().to_string());
        if let Some(name) = found { if !out.contains(&name) { out.push(name); } }
    }
    out
}

/// İki test kimliği aynı mı: birebir ya da biri diğerinin yol sonu (`backend/tests/x.py::a` ↔ `tests/x.py::a`).
pub fn same_test(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && !b.is_empty() && (a == b || a.ends_with(&format!("/{}", b)) || b.ends_with(&format!("/{}", a)))
}

/// MR'da düşen engelleyici job'ların hepsi taban dalın son bitmiş pipeline'ında da düşüyorsa beklenecek job adları.
/// `ours` ve `base`: (job adı, logdan çıkan düşen testler). Aynı adlı job tabanda da düşmüş olmalı; test adı çıkan job'da
/// ayrıca her düşen test tabandaki aynı job'da da düşmüş olmalı (aksi hâlde testlerden en az biri bu işin). Test adı
/// çıkmayan job (`contract-drift`, derleme, lint) yalnız iki tarafta da test adı çıkmadıysa adla eşleşir: tabanda belli
/// testler düşerken bizde test adı çıkmıyorsa (içe aktarma, sözdizimi, toplama hatası) job'u bu iş kırmış olabilir.
pub fn base_broken_jobs(ours: &[(String, Vec<String>)], base: &[(String, Vec<String>)]) -> Option<Vec<String>> {
    if ours.is_empty() { return None; }
    let mut names: Vec<String> = Vec::new();
    for (name, tests) in ours {
        let (_, base_tests) = base.iter().find(|(b, _)| b == name)?;
        if tests.is_empty() != base_tests.is_empty() { return None; }
        if !tests.iter().all(|t| base_tests.iter().any(|b| same_test(t, b))) { return None; }
        if !names.contains(name) { names.push(name.clone()); }
    }
    Some(names)
}

/// Taban kırık beklemesinin MR notu.
pub fn base_broken_note(base_branch: &str, base_pipeline: u64, jobs: &[String], product: &str) -> String {
    format!("CI'da düşen job'lar ({}) taban dal {} pipeline #{}'de de düşüyor. Bu işe ait değil; yeniden koşturma ve CI düzeltme turu açılmadı, taban düzelince {product} dalı eşitleyip sürecek.",
        jobs.join(", "), base_branch, base_pipeline)
}

/// CI'da düşen her engelleyici job'un düşen testleri belli ve hepsi taban dalda da düşüyorsa (son taban pipeline'ı ya da
/// yerel kontrolün "önceden düşen" listesi) iş bunu düzeltmez: CI düzeltme turu açılmaz, MR'a not düşülür.
/// Test adı çıkmayan job (lint, build) varsa karar verilemez, `false`.
pub fn ci_failures_preexisting(ours: &[(String, Vec<String>)], failing_on_base: &[String]) -> bool {
    !ours.is_empty() && ours.iter().all(|(_, tests)| !tests.is_empty()
        && tests.iter().all(|t| failing_on_base.iter().any(|b| same_test(t, b))))
}

/// Yerel kontrolün "önceden düşen" (tabanda da düşen) testleri CI adlarıyla kıyaslanacak biçimde.
pub fn preexisting_test_ids(summary: Option<&CheckSummary>) -> Vec<String> {
    summary.map(|s| preexisting_failures(s).into_iter().flat_map(|t| {
        let mut ids = Vec::new();
        if !t.file.is_empty() && !t.name.is_empty() { ids.push(format!("{}::{}", t.file, t.name)); ids.push(format!("{} > {}", t.file, t.name)); }
        if t.file.is_empty() && !t.name.is_empty() { ids.push(t.name.clone()); }
        ids
    }).collect()).unwrap_or_default()
}

// ── Açılışta sürdürme ─────────────────────────────────────────────────────

/// Uygulama kapanırken akışta olan iş açılışta kendiliğinden sürdürülsün mü (`auto_resume`). Durdurulmakta olan iş
/// (`stopping`) kullanıcı kararıdır, sürdürülmez; pipeline izleyicileri ayrı yoldan sürer.
pub fn resumes_on_start(previous_status: &str) -> bool {
    ACTIVE_STATUSES.contains(&previous_status) && previous_status != "stopping" && previous_status != "watching_ci"
}

/// Açılışta sürdürülecek işler: önce CLI `--retry` sırası, sonra kendiliğinden sürenler iş listesi sırasıyla.
/// Aynı iş iki kez başlatılmaz.
pub fn start_order(cli_retries: &[String], auto: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in cli_retries.iter().chain(auto.iter()) { if !out.contains(id) { out.push(id.clone()); } }
    out
}

// ── Node 20 tespiti ───────────────────────────────────────────────────────

pub fn detect_node_bin(configured: &str) -> Option<PathBuf> {
    if !configured.trim().is_empty() {
        let path = PathBuf::from(configured.trim());
        return if path.join(crate::platform::exe("node")).exists() { Some(path) } else { None };
    }
    // nvm-windows: `%NVM_HOME%\v20.x.y\node.exe` (bin klasörü yok).
    if cfg!(windows) {
        let root = std::env::var_os("NVM_HOME").map(PathBuf::from)?;
        let mut found: Vec<PathBuf> = std::fs::read_dir(&root).ok()?.filter_map(|e| e.ok()).map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("v20.")) && p.join("node.exe").exists()).collect();
        found.sort();
        return found.pop();
    }
    let home = crate::platform::home_dir()?;
    let versions = home.join(".nvm/versions/node");
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&versions).ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with("v20.")).unwrap_or(false))
        .collect();
    candidates.sort();
    if let Some(best) = candidates.pop() {
        let bin = best.join("bin");
        if bin.join("node").exists() { return Some(bin); }
    }
    let brew = PathBuf::from("/opt/homebrew/opt/node@20/bin");
    if brew.join("node").exists() { return Some(brew); }
    None
}

// ── Claude rapor ayrıştırma ───────────────────────────────────────────────

pub fn last_fenced_json(text: &str) -> Option<Value> {
    let mut best: Option<Value> = None;
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let lang = after[..body_start].trim();
        let body = &after[body_start..];
        let Some(end) = body.find("```") else { break };
        let candidate = body[..end].trim();
        if lang.is_empty() || lang.eq_ignore_ascii_case("json") {
            if let Ok(value) = serde_json::from_str::<Value>(candidate) {
                if value.is_object() { best = Some(value); }
            }
        }
        rest = &body[end + 3..];
    }
    if best.is_none() {
        // çitsiz düz JSON
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) { best = Some(value); }
        }
    }
    best
}

pub fn extract_report(structured: Option<&Value>, text: &str) -> Result<ClaudeReport, String> {
    let value = structured.cloned().or_else(|| last_fenced_json(text)).ok_or("Claude rapor JSON'u üretmedi.")?;
    serde_json::from_value::<ClaudeReport>(value).map_err(|e| format!("Rapor JSON'u şemaya uymuyor: {}", e))
}

pub fn extract_review(structured: Option<&Value>, text: &str) -> Result<ReviewVerdict, String> {
    let value = structured.cloned().or_else(|| last_fenced_json(text)).ok_or("İnceleme JSON'u üretilmedi.")?;
    serde_json::from_value::<ReviewVerdict>(value).map_err(|e| format!("İnceleme JSON'u şemaya uymuyor: {}", e))
}

#[cfg(test)]
pub fn validate_report(report: &ClaudeReport, issue_id: &str) -> Vec<String> { validate_report_profile(&ProjectProfile::sample(), report, issue_id) }

pub fn validate_report_profile(profile: &ProjectProfile, report: &ClaudeReport, issue_id: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if report.status != "done" {
        problems.push(format!("Claude durumu: {} ({})", report.status,
            report.blocked_reason.clone().unwrap_or_else(|| "sebep verilmedi".into())));
    }
    if report.files.is_empty() { problems.push("files listesi boş".into()); }
    for path in &report.files {
        if !safe_rel_path(path) { problems.push(format!("güvensiz yol: {}", path)); }
    }
    if !commit_title_valid_profile(profile, &report.commit_title, issue_id) {
        problems.push(format!("commit_title kalıba uymuyor: {}", report.commit_title));
    }
    problems
}

// ─────────────────────────────────────────────────────────────────────────

/// Aynı klonda eşzamanlı iki `git fetch` aynı uzak ref'i güncellemeye çalışınca biri kilit yarışıyla düşer
/// ("cannot lock ref", "unable to update local ref"). Geçicidir; yeniden denenir.
pub fn is_ref_lock_race(error: &str) -> bool {
    error.contains("cannot lock ref") || error.contains("unable to update local ref") || error.contains("Unable to create '") && error.contains(".lock'")
}

/// `git status --porcelain` içinde yalnız `git add -N` ile işaretlenmiş (" A") yollar.
pub fn intent_to_add_paths(porcelain: &str) -> Vec<&str> {
    porcelain.lines().filter_map(|line| line.strip_prefix(" A ")).collect()
}

// ── Claude kullanımı ──────────────────────────────────────────────────────

/// Claude Code'un anahtar zincirindeki oturum kaydından erişim anahtarı.
pub fn claude_oauth_token(credentials: &str) -> Option<String> {
    let value: Value = serde_json::from_str(credentials.trim()).ok()?;
    value["claudeAiOauth"]["accessToken"].as_str().filter(|token| !token.is_empty()).map(str::to_string)
}

/// `/api/oauth/usage` cevabı. Açık 5 saatlik pencere yoksa alan `null` gelir.
pub fn parse_claude_usage(value: &Value) -> ClaudeUsage {
    let window = |key: &str| value.get(key).filter(|w| w.is_object()).map(|w| UsageWindow {
        utilization: w["utilization"].as_f64().unwrap_or_default(),
        resets_at: w["resets_at"].as_str().map(str::to_string),
    });
    ClaudeUsage { five_hour: window("five_hour"), seven_day: window("seven_day"), error: None }
}

/// Codex oturum günlüğündeki son geçerli kullanım kaydı; bozuk ve yarım satırlar atlanır.
pub fn parse_codex_rate_limits(jsonl: &str) -> Option<ClaudeUsage> {
    jsonl.lines().rev().find_map(|line| {
        let value: Value = serde_json::from_str(line).ok()?;
        let payload = &value["payload"];
        if value["type"] != "event_msg" || payload["type"] != "token_count" { return None; }
        let limits = payload.get("rate_limits")?.as_object()?;
        let mut usage = ClaudeUsage::default();
        for key in ["primary", "secondary"] {
            let Some(window) = limits.get(key).filter(|w| w.is_object()) else { continue };
            let Some(utilization) = window["used_percent"].as_f64() else { continue };
            let target = match window.get("window_minutes") {
                Some(minutes) => match minutes.as_u64() {
                    Some(300) => &mut usage.five_hour,
                    Some(10080) => &mut usage.seven_day,
                    _ => continue,
                },
                None if key == "primary" => &mut usage.five_hour,
                None => &mut usage.seven_day,
            };
            let resets_at = window["resets_at"].as_i64()
                .and_then(|seconds| chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0))
                .map(|at| at.to_rfc3339());
            *target = Some(UsageWindow { utilization, resets_at });
        }
        if usage.five_hour.is_some() || usage.seven_day.is_some() { Some(usage) } else { None }
    })
}

// ── MR açıklaması, yeniden deneme ve döngü bekçisi ───────────────────────

/// Üretilen MR açıklaması GitLab'a son yazılandan farklı mı (satır sonu ve kenar boşlukları sayılmaz).
pub fn mr_description_changed(sent: &str, current: &str) -> bool {
    let norm = |t: &str| t.replace("\r\n", "\n").lines().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n").trim().to_string();
    norm(sent) != norm(current)
}

/// "Kaldığı yerden devam et" hangi aşamadan başlasın. Kod aşamasına bekleyen düzeltme olmadan dönülürse (bellekteki
/// düzeltme uygulama kapanınca kaybolur) Claude son günlük satırlarıyla, yani eski kontrol sonucuyla çalışıyordu.
/// İş daha önce raporla bitmiş bir kod turu geçirdiyse önce kontroller güncel ağaçta koşar; düşen bir şey varsa
/// düzeltme turu taze sonuçla açılır. Claude'un kendisi engel bildirdiyse kontrol değil Claude sürer.
pub fn retry_start(start: Phase, pending_fix: bool, has_report: bool, stop_reason: Option<&str>) -> Phase {
    // Kullanım sınırında yarıda kalan Claude turu (düzeltme turu olabilir) atlanmaz; kaldığı yerden sürer.
    // Eksik çizelge/kanıtla duran iş de Claude'dan sürer; kontrollere atlarsa eksik rapor MR'a giderdi.
    let claude_owes = matches!(stop_reason, Some(stop_reason::CLAUDE_BLOCKED | stop_reason::USAGE_LIMIT | stop_reason::INCOMPLETE | stop_reason::SPLIT_PROPOSED));
    if start == Phase::Code && !pending_fix && has_report && !claude_owes {
        Phase::LocalChecks
    } else { start }
}

/// Yeniden denemede sıfırlanacak tur sayaçları (düzeltme, inceleme, CI). Hak bittiği için duran iş sayaç sıfırlanmadan
/// sürdürülünce ilk turda yine "hak bitti" ile duruyordu (ör. düzeltme 3/3, inceleme 6; state.json elle düzeltildi).
pub fn rounds_reset_on_retry(stop_reason: Option<&str>) -> (bool, bool, bool) {
    match stop_reason {
        Some(stop_reason::MAX_FIX_ROUNDS | stop_reason::UNLISTED_CHANGES | stop_reason::MERGE_CONFLICT | stop_reason::INCOMPLETE) => (true, false, false),
        Some(stop_reason::MAX_REVIEW_ROUNDS) => (false, true, false),
        Some(stop_reason::MAX_CI_ROUNDS) => (false, false, true),
        Some(stop_reason::LOOP_DETECTED) => (true, true, false),
        _ => (false, false, false),
    }
}

/// Bir akış koşusunda aynı aşamaya aynı kodla (çalışma ağacı ve HEAD) kaçıncı kez gelindiğini sayar. Sınır aşılırsa
/// akış durur ve kullanıcıya haber verilir (ör. aynı ağaçta kontrol, ölçüm, eşitleme tekrar tekrar döndü).
#[derive(Default)]
pub struct LoopGuard {
    seen: std::collections::HashMap<String, u32>,
}

pub const LOOP_LIMIT: u32 = 4;

impl LoopGuard {
    /// Ziyaret sayısını döndürür. Ağaç özeti alınamadıysa sayılmaz (0).
    pub fn visit(&mut self, phase: Phase, tree: Option<&str>, head: &str) -> u32 {
        let Some(tree) = tree.filter(|t| !t.is_empty()) else { return 0 };
        let count = self.seen.entry(format!("{}|{}|{}", phase.as_str(), tree, head.trim())).or_insert(0);
        *count += 1;
        *count
    }
}

/// Kayıtlı benchmark sonucu güncel kodu mu anlatıyor: ölçüm açık, ölçülen ağaç ve son geçen kontrolün ağacı aynı.
pub fn bench_is_current(enabled: bool, bench_tree: Option<&str>, checks_tree: Option<&str>) -> bool {
    enabled && bench_tree.is_some() && bench_tree == checks_tree
}

/// Döngü bekçisinin saydığı aşamalar: ağır ya da dış dünyaya bakan adımlar. Hafif adımlar (stage, commit, push) bunların
/// arasında zaten tekrar eder.
pub fn loop_guarded(phase: Phase) -> bool {
    matches!(phase, Phase::Code | Phase::LocalChecks | Phase::Bench | Phase::Review | Phase::SyncBase | Phase::WatchCi)
}

/// Bu giriş döngü bekçisine sayılır mı. Eksiksizlik turu `max_fix_rounds` ile zaten sınırlı. "Pipeline yeniden koşuyor ya
/// da yeşil, izlemeye dön" geçişi kod döngüsü değildir: aynı commit art arda yeniden koşturulunca (#12, #13, #14, #15)
/// her dönüş sayılırsa iş 4. dönüşte `loop_detected` ile duruyordu.
pub fn loop_guard_counts(phase: Phase, completeness_round: bool, rewatch: bool) -> bool {
    loop_guarded(phase) && !completeness_round && !(rewatch && phase == Phase::WatchCi)
}

/// Claude Code'un oturum anahtarını tuttuğu anahtar zinciri kaydının adı. Varsayılan klasörde
/// `Claude Code-credentials`; `CLAUDE_CONFIG_DIR` verilince yolun SHA-256 özetinin ilk 8 hanesi eklenir.
pub fn claude_keychain_service(config_dir_sha256: Option<&str>) -> String {
    match config_dir_sha256.map(str::trim).filter(|h| h.len() >= 8) {
        Some(hash) => format!("Claude Code-credentials-{}", &hash[..8]),
        None => "Claude Code-credentials".into(),
    }
}

/// Ayardaki Claude oturum klasörü: `~` açılır; boşsa ya da varsayılan `~/.claude` ise `None` (ortam değişkeni verilmez).
pub fn claude_config_dir(setting: &str, home: &str) -> Option<String> {
    let raw = setting.trim().trim_end_matches('/');
    if raw.is_empty() { return None; }
    let path = match raw.strip_prefix('~') { Some(rest) => format!("{}{}", home.trim_end_matches('/'), rest), None => raw.to_string() };
    if path == format!("{}/.claude", home.trim_end_matches('/')) { None } else { Some(path) }
}

// ── Onayı azaltma (R3) ────────────────────────────────────────────────────

/// `git diff --numstat --no-renames` çıktısı: dosya başına eklenen + silinen satır. İkili dosya (`-`) için `None`.
pub fn numstat_counts(numstat: &str) -> Vec<(String, Option<u32>)> {
    numstat.lines().filter_map(|line| {
        let mut parts = line.splitn(3, '\t');
        let added = parts.next()?;
        let removed = parts.next()?;
        let path = parts.next()?.trim();
        if path.is_empty() { return None; }
        let lines = match (added.parse::<u32>(), removed.parse::<u32>()) { (Ok(a), Ok(r)) => Some(a + r), _ => None };
        Some((path.to_string(), lines))
    }).collect()
}

/// Notta `<dosya>: gerekçe` kalıbı var mı (istemdeki biçim, ör. `service.py: yeni parametre geçişi`). Ad tam dosya adı
/// olmalı (`app_settings.py` `settings.py` sayılmaz); addan sonra isteğe bağlı kapanış işareti (`, ', ", *) ve iki nokta gelir.
/// Yalnız adın geçmesi ("Dockerfile'a dokunmadım") gerekçe sayılmaz.
pub fn note_explains(notes: &str, name: &str) -> bool {
    let notes = notes.to_lowercase();
    let name = name.to_lowercase();
    if name.is_empty() { return false; }
    notes.match_indices(&name).any(|(at, _)| {
        let before_ok = notes[..at].chars().next_back().map_or(true, |c| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '-'));
        let rest = notes[at + name.len()..].trim_start_matches(|c| matches!(c, '`' | '\'' | '"' | '*'));
        before_ok && rest.starts_with(':')
    })
}

/// Onay kapısı kapalıyken mıknatıs dosya değişikliği işi durdurmadan geçebilir mi (`magnet_small_ok`).
/// Geçer: toplam değişiklik `max_lines` satırı aşmıyor, her dosyanın satır sayısı okunabildi, bağımsız inceleme dosyanın
/// diff'ini okudu ve Claude'un kendi notunda her dosya için `<ad>: gerekçe` var. `notes` Slipway not eklemeden önceki
/// Claude notu olmalı (`Job::claude_notes`). `Ok` MR notuna ve günlüğe yazılacak satır, `Err` durdurma gerekçesi.
/// git'in tırnakladığı yol (özel karakter) ya da birleştirme ortası numstat'ı `None` ya da fazla sayı verir; iş durur, güvenli yön.
pub fn magnet_tolerated(changes: &[(String, Option<u32>)], notes: &str, review_unread: &[String], max_lines: u32) -> Result<String, String> {
    if changes.is_empty() { return Err("Mıknatıs dosyanın değişikliği okunamadı.".into()); }
    if let Some((path, _)) = changes.iter().find(|(_, lines)| lines.is_none()) {
        return Err(format!("Mıknatıs dosyanın satır sayısı okunamadı (ikili ya da yeniden adlandırılmış olabilir): {}", path));
    }
    let unread: Vec<&str> = changes.iter().map(|(path, _)| path.as_str())
        .filter(|path| review_unread.iter().any(|u| u.trim().trim_start_matches("./") == *path)).collect();
    if !unread.is_empty() {
        return Err(format!("Bağımsız inceleme mıknatıs dosyanın diff'ini okumadı: {}", unread.join(", ")));
    }
    let total: u32 = changes.iter().filter_map(|(_, lines)| *lines).sum();
    if total > max_lines {
        return Err(format!("Mıknatıs değişikliği {} satır, küçük değişiklik sınırı {} satır.", total, max_lines));
    }
    let unexplained: Vec<&str> = changes.iter().map(|(path, _)| path.as_str())
        .filter(|path| !note_explains(notes, path.rsplit('/').next().unwrap_or(path)))
        .collect();
    if !unexplained.is_empty() {
        return Err(format!("Mıknatıs dosya için MR notunda gerekçe yok: {}", unexplained.join(", ")));
    }
    let names: Vec<&str> = changes.iter().map(|(path, _)| path.as_str()).collect();
    Ok(format!("Mıknatıs dosyada küçük ve gerekçeli değişiklik ({} satır, sınır {}): {}. İş durmadı, teknik lider MR'da bakmalı.",
        total, max_lines, names.join(", ")))
}

/// Ekip MR satır sınırı; otomatik onay bu sınırı ayardan yüksek olsa da aşmaz.

/// Otomatik onay kararının girdileri (push ve MR öncesi).
#[derive(Clone, Debug, Default)]
pub struct ApprovalFacts {
    /// Son yerel kontrol koşusu var ve kapı adımlarının hepsi geçti (`ok_strict`).
    pub checks_clean: bool,
    /// Son bağımsız inceleme eksiksiz bitti (kullanıcının kabul ettiği eksik ya da tamamlanamayan inceleme değil).
    pub review_complete: bool,
    pub review_risks: Vec<String>,
    pub criteria: Vec<CriterionCheck>,
    pub diff_lines: u32,
    /// Ayardaki diff sınırı; 0 ya da 400'den büyükse ekip sınırı (400) geçerli.
    pub max_diff_lines: u32,
    pub migration: bool,
    pub magnet: Vec<String>,
    pub report_mismatch: Vec<String>,
    pub bench_regression: bool,
}

/// `auto_approve`: onay kapısı açıkken push ve MR onayı kullanıcıya sorulmadan verilir mi. `Ok` geçiş gerekçesi,
/// `Err` onayı gerektiren nedenler. Belirsiz her durum onaya düşer.
pub fn auto_approve_decision_profile(profile: &ProjectProfile, facts: &ApprovalFacts) -> Result<String, Vec<String>> {
    let mut reasons: Vec<String> = Vec::new();
    if !facts.checks_clean { reasons.push("yerel kontroller temiz değil ya da koşulmadı".into()); }
    if !facts.review_complete { reasons.push("bağımsız inceleme eksiksiz bitmedi".into()); }
    if !facts.review_risks.is_empty() { reasons.push(format!("inceleme riski var ({})", facts.review_risks.len())); }
    if facts.criteria.is_empty() { reasons.push("kabul ölçütü çizelgesi yok".into()); }
    for c in &facts.criteria {
        match c.status.as_str() {
            "met" if c.evidence.trim().is_empty() => reasons.push(format!("ölçüt kanıtsız: {}", c.criterion)),
            "met" => {}
            "deferred" => reasons.push(format!("ölçüt ertelendi: {}", c.criterion)),
            _ => reasons.push(format!("ölçüt karşılanmadı: {}", c.criterion)),
        }
    }
    let limit = if facts.max_diff_lines == 0 { profile.team_diff_limit } else { facts.max_diff_lines.min(profile.team_diff_limit) };
    if facts.diff_lines > limit { reasons.push(format!("diff {} satır, sınır {}", facts.diff_lines, limit)); }
    if facts.migration { reasons.push("migration var".into()); }
    if !facts.magnet.is_empty() { reasons.push(format!("mıknatıs dosya: {}", facts.magnet.join(", "))); }
    if !facts.report_mismatch.is_empty() { reasons.push(format!("rapor ile commit uyuşmuyor: {}", facts.report_mismatch.join(", "))); }
    if facts.bench_regression { reasons.push("benchmark gerilemesi".into()); }
    if !reasons.is_empty() { return Err(reasons); }
    Ok(format!("kontroller temiz, inceleme eksiksiz ve risksiz, {} ölçüt karşılandı, diff {} satır (sınır {}), migration ve mıknatıs yok",
        facts.criteria.len(), facts.diff_lines, limit))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn auto_approve_decision(facts: &ApprovalFacts) -> Result<String, Vec<String>> { auto_approve_decision_profile(&ProjectProfile::sample(), facts) }

/// Commit'teki dosyalar ile rapor listesi arasındaki fark (yalnız birinde olan, derleme artıkları hariç).
pub fn report_mismatch(committed: &[String], reported: &[String]) -> Vec<String> {
    let committed: HashSet<&str> = committed.iter().map(|s| s.trim()).filter(|s| !s.is_empty() && !is_artifact(s)).collect();
    let reported: HashSet<&str> = reported.iter().map(|s| s.trim()).filter(|s| !s.is_empty() && !is_artifact(s)).collect();
    let mut out: Vec<String> = committed.symmetric_difference(&reported).map(|s| s.to_string()).collect();
    out.sort();
    out
}


/// İş açıklaması kabul ölçütü bölümü içeriyor mu (otomatik başlatma koşulu).
pub fn has_acceptance_criteria_profile(profile: &ProjectProfile, description: &str) -> bool {
    let lower = description.to_lowercase();
    profile.acceptance_keywords.iter().any(|needle| lower.contains(needle))
}

#[cfg(test)]
#[allow(dead_code)]
pub fn has_acceptance_criteria(description: &str) -> bool { has_acceptance_criteria_profile(&ProjectProfile::sample(), description) }

/// `auto_start`: iş kendiliğinden başlatılamıyorsa nedeni; `None` uygun.
#[cfg(test)]
pub fn auto_start_block(issue: &Issue, project: &str, types: &[String], start_state: &str, has_job: bool, keep_open: bool) -> Option<String> {
    let closed = crate::model::TrackerStates::default().closed;
    auto_start_block_profile(&ProjectProfile::sample(), issue, project, types, start_state, &closed, has_job, keep_open)
}

/// `closed`: işin bittiği, Slipway'in yeniden başlatmayacağı durumlar (`tracker.states.closed`).
#[allow(clippy::too_many_arguments)]
pub fn auto_start_block_profile(profile: &ProjectProfile, issue: &Issue, project: &str, types: &[String], start_state: &str, closed: &[String], has_job: bool, keep_open: bool) -> Option<String> {
    if has_job { return Some("Slipway'de kaydı var".into()); }
    if keep_open { return Some("parça parça teslim ediliyor (keep_open_issues), yalnız elle başlatılır".into()); }
    if issue.project != project { return Some(format!("proje {} değil", project)); }
    if !types.iter().any(|t| t.eq_ignore_ascii_case(&issue.kind)) { return Some(format!("tip başlatılabilir değil ({})", if issue.kind.is_empty() { "yok" } else { &issue.kind })); }
    if closed.iter().any(|s| s == &issue.state) { return Some(format!("durum açık değil ({})", issue.state)); }
    if !start_state.trim().is_empty() && issue.state.eq_ignore_ascii_case(start_state.trim()) { return Some(format!("zaten {} durumunda, elle sürüyor olabilir", issue.state)); }
    if issue.mr_url.is_some() && issue.mr_state.as_deref() != Some("closed") { return Some("açık ya da birleşmiş MR'ı var".into()); }
    if !has_acceptance_criteria_profile(profile, &issue.description) { return Some("açıklamada kabul ölçütü yok".into()); }
    if !issue.open_dependencies.is_empty() { return Some(format!("çözülmemiş bağımlılık: {}", issue.open_dependencies.join(", "))); }
    None
}

fn issue_number(id: &str) -> u64 { id.rsplit('-').next().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX) }

/// Kendiliğinden başlatılacak iş: akışta iş yokken, uygun işlerden numarası en küçük olan (en eski). Aynı anda en çok bir iş.
pub fn auto_start_choice(candidates: &[(String, Option<String>)], in_flow: usize) -> Option<String> {
    if in_flow > 0 { return None; }
    candidates.iter().filter(|(_, block)| block.is_none()).map(|(id, _)| id).min_by_key(|id| (issue_number(id), id.to_string())).cloned()
}

/// Eşitlemede kendiliğinden başlatılacak iş. Uygulama açılışındaki ilk eşitlemede (`initialized` false) ve GitLab MR
/// bilgisi okunamadığında başlatılmaz: MR bilgisi yokken açık MR'ı olan iş de uygun görünür.
pub fn auto_start_pick(candidates: &[(String, Option<String>)], in_flow: usize, initialized: bool, mr_links_ok: bool) -> Option<String> {
    if !initialized || !mr_links_ok { return None; }
    auto_start_choice(candidates, in_flow)
}

/// `auto_start` için akışta sayılan durumlar: bitmemiş her iş. Kullanıcı bekleyen iş (`needs_attention`,
/// `awaiting_approval`, `split_proposed`, açılışta yarıda kalan) de sayılır: yoksa kesintide (Colima kapalı, ön kontrol
/// `infra_error`) her eşitleme bir sonraki işi başlatır ve o da düşer, bekleyen işin yanına yenisi açılır.
/// Yalnız bitmiş (`done`, `closed`), kullanıcının durdurduğu (`stopped`) ve MR'ı açık olup taban dalın düzelmesini
/// bekleyen (`base_broken`) iş sayılmaz: sonuncusunun işi bitmiştir, taban günlerce kırık kalabilir.
pub fn counts_in_flow(status: &str) -> bool {
    !matches!(status, "done" | "closed" | "stopped" | "base_broken")
}

#[cfg(test)]
mod r3_tests {
    use super::*;
    use serde_json::json;

    fn crit(status: &str, evidence: &str) -> CriterionCheck {
        CriterionCheck { criterion: "Liste filtrelenir".into(), status: status.into(), evidence: evidence.into() }
    }

    fn clean() -> ApprovalFacts {
        ApprovalFacts { checks_clean: true, review_complete: true, criteria: vec![crit("met", "test_x geçti")], diff_lines: 120, max_diff_lines: 400, ..Default::default() }
    }

    #[test]
    fn old_config_and_job_json_load_with_new_fields_off() {
        let config = crate::model::migrate_v1_to_v2(serde_json::from_str(r#"{"auto_start":true,"require_mr_approval":false,"max_diff_lines":400}"#).unwrap());
        assert!(config.flow.auto_start && !config.flow.auto_approve && !config.flow.magnet_small_ok && config.flow.magnet_small_lines == 10);
        let job: Job = serde_json::from_value(json!({"id":"1","issue_id":"ABC-1","title":"t","branch":"b","base_branch":"master","worktree":"",
            "status":"done","message":"","logs":[],"mr_url":null,"mr_iid":null,"ci_status":null,"session_id":"s","created_at":"","updated_at":""})).unwrap();
        assert!(!job.review_complete && job.review_risks.is_empty());
        let issue: Issue = serde_json::from_value(json!({"id":"ABC-1","summary":"s","description":"","project":"ABC","kind":"Bug","state":"Open","url":"","updated":0})).unwrap();
        assert!(issue.open_dependencies.is_empty() && issue.auto_start_block.is_none());
    }

    #[test]
    fn numstat_counts_reads_lines_and_binary() {
        let out = numstat_counts("3\t2\tbackend/Dockerfile\n-\t-\tlogo.png\n\n10\t0\tdocker-compose.yml\n");
        assert_eq!(out, vec![("backend/Dockerfile".to_string(), Some(5)), ("logo.png".to_string(), None), ("docker-compose.yml".to_string(), Some(10))]);
    }

    #[test]
    fn small_explained_magnet_passes() {
        let changes = vec![("backend/app/modules/payments/service.py".to_string(), Some(2))];
        let note = magnet_tolerated(&changes, "- service.py: yeni parametre geçişi, davranış aynı", &[], 10).unwrap();
        assert!(note.contains("2 satır") && note.contains("service.py"));
        assert!(magnet_tolerated(&changes, "- `service.py`: yeni parametre", &[], 10).is_ok());
    }

    #[test]
    fn large_unexplained_or_unreadable_magnet_stops() {
        let big = vec![("Dockerfile".to_string(), Some(8)), ("docker-compose.yml".to_string(), Some(5))];
        assert!(magnet_tolerated(&big, "Dockerfile: a\ndocker-compose.yml: b", &[], 10).unwrap_err().contains("13 satır"));
        let small = vec![("Dockerfile".to_string(), Some(3)), ("backend/prompts.py".to_string(), Some(1))];
        let err = magnet_tolerated(&small, "Dockerfile: imaj etiketi", &[], 10).unwrap_err();
        assert!(err.contains("prompts.py") && !err.contains("Dockerfile,"));
        assert!(magnet_tolerated(&[("logo.png".to_string(), None)], "logo.png: x", &[], 10).is_err());
        assert!(magnet_tolerated(&[], "", &[], 10).is_err());
        // Sınır dahil.
        assert!(magnet_tolerated(&[("Dockerfile".to_string(), Some(10))], "dockerfile: güncellendi", &[], 10).is_ok());
    }

    #[test]
    fn magnet_justification_needs_name_colon_pattern() {
        let cfg = vec![("backend/app/settings.py".to_string(), Some(2))];
        // Yalnız adın geçmesi, olumsuz cümle ya da daha uzun bir dosya adının parçası gerekçe değil.
        assert!(magnet_tolerated(&cfg, "settings.py güncellendi", &[], 10).is_err());
        assert!(magnet_tolerated(&cfg, "app_settings.py: yeni alan", &[], 10).is_err());
        assert!(magnet_tolerated(&[("Dockerfile".to_string(), Some(1))], "Dockerfile'a dokunmadım", &[], 10).is_err());
        assert!(magnet_tolerated(&cfg, "- settings.py: yeni ayar varsayılanı", &[], 10).is_ok());
        assert!(note_explains("**Dockerfile**: etiket", "Dockerfile"));
        assert!(!note_explains("", "Dockerfile") && !note_explains("x: y", ""));
    }

    #[test]
    fn app_notes_and_unread_review_do_not_justify_magnet() {
        let changes = vec![("backend/app/modules/payments/service.py".to_string(), Some(3))];
        // Slipway'in eklediği not dosya adını anar; Claude'un notunda gerekçe yoksa geçmez (çağıran yalnız Claude notunu verir).
        let app_note = "\n- Bağımsız inceleme şu dosyaların diff'ini okumadı: backend/app/modules/payments/service.py; bu dosyalar elle incelenmeli.";
        assert!(magnet_tolerated(&changes, "", &[], 10).is_err());
        assert!(magnet_tolerated(&changes, app_note, &[], 10).is_err());
        // Claude gerekçe yazmış olsa da inceleme diff'i okumadıysa geçmez.
        let unread = vec!["backend/app/modules/payments/service.py".to_string()];
        let err = magnet_tolerated(&changes, "service.py: parametre geçişi", &unread, 10).unwrap_err();
        assert!(err.contains("okumadı"));
        assert!(magnet_tolerated(&changes, "service.py: parametre geçişi", &["backend/other.py".to_string()], 10).is_ok());
    }

    #[test]
    fn auto_approve_passes_only_when_everything_is_clean() {
        let ok = auto_approve_decision(&clean()).unwrap();
        assert!(ok.contains("120 satır") && ok.contains("1 ölçüt"));
    }

    #[test]
    fn auto_approve_lists_every_blocker() {
        let facts = ApprovalFacts {
            checks_clean: false, review_complete: false, review_risks: vec!["r".into()],
            criteria: vec![crit("met", " "), crit("not_met", "x"), crit("deferred", "staging")],
            diff_lines: 401, max_diff_lines: 400, migration: true, magnet: vec!["Dockerfile".into()],
            report_mismatch: vec!["a.py".into()], bench_regression: true,
        };
        let reasons = auto_approve_decision(&facts).unwrap_err();
        assert_eq!(reasons.len(), 11, "{:?}", reasons);
        assert!(reasons.iter().any(|r| r.contains("kanıtsız")));
        assert!(reasons.iter().any(|r| r.contains("ertelendi")));
        assert!(reasons.iter().any(|r| r.contains("karşılanmadı")));
    }

    #[test]
    fn auto_approve_requires_criteria_and_team_diff_limit() {
        let mut facts = clean();
        facts.criteria.clear();
        assert_eq!(auto_approve_decision(&facts).unwrap_err(), vec!["kabul ölçütü çizelgesi yok".to_string()]);
        let mut facts = clean();
        facts.max_diff_lines = 900; facts.diff_lines = 450;
        assert!(auto_approve_decision(&facts).unwrap_err()[0].contains("sınır 400"));
        facts.max_diff_lines = 0;
        assert!(auto_approve_decision(&facts).is_err());
        facts.max_diff_lines = 200; facts.diff_lines = 250;
        assert!(auto_approve_decision(&facts).unwrap_err()[0].contains("sınır 200"));
    }

    #[test]
    fn report_mismatch_is_symmetric_and_ignores_artifacts() {
        let committed = vec!["a.py".to_string(), "b.py".to_string(), "x/__pycache__/m.pyc".to_string()];
        let reported = vec!["a.py".to_string(), "c.py".to_string()];
        assert_eq!(report_mismatch(&committed, &reported), vec!["b.py".to_string(), "c.py".to_string()]);
        assert!(report_mismatch(&["a.py".into()], &["a.py".into()]).is_empty());
    }

    #[test]
    fn acceptance_criteria_detection() {
        assert!(has_acceptance_criteria("## Kabul Kriterleri\n- liste filtrelenir"));
        assert!(has_acceptance_criteria("Kabul ölçütü: 200 döner"));
        assert!(has_acceptance_criteria("Acceptance Criteria:\n- ok"));
        assert!(!has_acceptance_criteria("Liste yavaş, hızlandır."));
    }

    #[test]
    fn open_dependencies_reads_depends_on_links() {
        let links = json!([
            {"direction":"OUTWARD","linkType":{"name":"Depend","sourceToTarget":"depends on","targetToSource":"is required for"},
             "issues":[{"idReadable":"ABC-1","resolved":null},{"idReadable":"ABC-2","resolved":1700000000000_i64}]},
            {"direction":"INWARD","linkType":{"name":"Depend","sourceToTarget":"depends on","targetToSource":"is required for"},
             "issues":[{"idReadable":"ABC-3","resolved":null}]},
            {"direction":"BOTH","linkType":{"name":"Relates","sourceToTarget":"relates to","targetToSource":"relates to"},
             "issues":[{"idReadable":"ABC-4","resolved":null}]}
        ]);
        assert_eq!(open_dependencies(&links), vec!["ABC-1".to_string()]);
        assert!(open_dependencies(&Value::Null).is_empty());
    }

    fn ready_issue(id: &str) -> Issue {
        Issue { id: id.into(), project: "ABC".into(), kind: "Bug".into(), state: "Open".into(), description: "Kabul kriterleri: x".into(), ..Default::default() }
    }

    #[test]
    fn auto_start_block_explains_each_reason() {
        let types = vec!["Bug".to_string(), "Task".to_string()];
        let block = |issue: &Issue, has_job: bool| auto_start_block(issue, "ABC", &types, "In Progress", has_job, false);
        assert_eq!(block(&ready_issue("ABC-1"), false), None);
        assert!(block(&ready_issue("ABC-1"), true).unwrap().contains("kaydı var"));
        assert!(block(&Issue { project: "INF".into(), ..ready_issue("INF-1") }, false).unwrap().contains("proje"));
        assert!(block(&Issue { kind: "Epic".into(), ..ready_issue("ABC-1") }, false).unwrap().contains("tip"));
        assert!(block(&Issue { state: "Done".into(), ..ready_issue("ABC-1") }, false).unwrap().contains("açık değil"));
        assert!(block(&Issue { state: "In Progress".into(), ..ready_issue("ABC-1") }, false).unwrap().contains("zaten"));
        assert!(block(&Issue { mr_url: Some("u".into()), mr_state: Some("opened".into()), ..ready_issue("ABC-1") }, false).unwrap().contains("MR"));
        assert_eq!(block(&Issue { mr_url: Some("u".into()), mr_state: Some("closed".into()), ..ready_issue("ABC-1") }, false), None);
        assert!(block(&Issue { description: "hızlandır".into(), ..ready_issue("ABC-1") }, false).unwrap().contains("kabul"));
        assert!(block(&Issue { open_dependencies: vec!["ABC-9".into()], ..ready_issue("ABC-1") }, false).unwrap().contains("ABC-9"));
    }

    #[test]
    fn auto_start_choice_takes_oldest_ready_and_only_when_idle() {
        let candidates = vec![("ABC-815".to_string(), None), ("ABC-99".to_string(), None), ("ABC-10".to_string(), Some("kabul yok".to_string()))];
        assert_eq!(auto_start_choice(&candidates, 0), Some("ABC-99".to_string()));
        assert_eq!(auto_start_choice(&candidates, 1), None);
        assert_eq!(auto_start_choice(&[("ABC-1".to_string(), Some("x".to_string()))], 0), None);
        assert!(counts_in_flow("coding") && counts_in_flow("watching_ci") && counts_in_flow(WAITING_LIMIT));
        // Kullanıcı bekleyen ya da kesintide düşen iş akışta sayılır: arkasından yeni iş başlamaz.
        for status in ["needs_attention", "awaiting_approval", "split_proposed", "queued"] { assert!(counts_in_flow(status), "{}", status); }
        assert!(!counts_in_flow("done") && !counts_in_flow("closed") && !counts_in_flow("stopped"));
        assert_eq!(auto_start_choice(&[("ABC-1".into(), None)], 1), None);
    }

    #[test]
    fn auto_start_pick_waits_for_first_sync_and_mr_links() {
        let candidates = vec![("ABC-7".to_string(), None)];
        assert_eq!(auto_start_pick(&candidates, 0, true, true), Some("ABC-7".to_string()));
        assert_eq!(auto_start_pick(&candidates, 0, false, true), None);
        assert_eq!(auto_start_pick(&candidates, 0, true, false), None);
        assert_eq!(auto_start_pick(&candidates, 1, true, true), None);
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn migration_flag_with_migration_already_on_branch_does_not_stop() {
        use super::migration_flag_without_new_file as f;
        let own = vec!["backend/alembic/versions/131_email_deliveries.py".to_string()];
        assert!(f(&own, &[]).is_ok());
        assert!(f(&own, &own).is_ok());
        assert!(f(&own, &["backend/alembic/versions/130_support_requests.py".to_string()]).is_err());
        assert!(f(&[], &[]).is_err());
    }

    #[test]
    fn transient_claude_errors_are_retried_permanent_ones_are_not() {
        use super::{is_transient_claude_error as t, transient_retry_wait_secs as w};
        assert!(t("Claude Code hata bildirdi (success): API Error: Your computer went to sleep mid-response. The response above may be incomplete."));
        assert!(t("Claude Code hata bildirdi (success): Request timed out"));
        assert!(t("API Error: 529 {\"type\":\"overloaded_error\"}"));
        assert!(!t("No conversation found with session ID: 5296-5030"));
        assert!(!t("Claude 90 dakika içinde bitmedi (fixing-1)."));
        assert!(!t("API Error: Credit balance is too low"));
        assert!(!t("Claude durduruldu."));
        assert_eq!((w(1), w(3), w(4)), (Some(60), Some(900), None));
    }

    #[test]
    fn mr_description_change_ignores_whitespace() {
        use super::mr_description_changed;
        assert!(!mr_description_changed("a\r\nb  \n", "a\nb"));
        assert!(mr_description_changed("", "a"));
        assert!(mr_description_changed("## Ne\n\nx", "## Ne\n\ny"));
    }

    #[test]
    fn retry_reruns_checks_before_stale_fix() {
        use super::retry_start;
        use crate::model::{stop_reason, Phase};
        assert_eq!(retry_start(Phase::Code, false, true, Some(stop_reason::APP_RESTART)), Phase::LocalChecks);
        assert_eq!(retry_start(Phase::Code, false, true, Some(stop_reason::INFRA_ERROR)), Phase::LocalChecks);
        assert_eq!(retry_start(Phase::Code, true, true, Some(stop_reason::APP_RESTART)), Phase::Code);
        assert_eq!(retry_start(Phase::Code, false, false, Some(stop_reason::APP_RESTART)), Phase::Code);
        assert_eq!(retry_start(Phase::Code, false, true, Some(stop_reason::CLAUDE_BLOCKED)), Phase::Code);
        assert_eq!(retry_start(Phase::Bench, false, true, None), Phase::Bench);
    }

    #[test]
    fn retry_resets_exhausted_counter() {
        use super::rounds_reset_on_retry;
        use crate::model::stop_reason;
        assert_eq!(rounds_reset_on_retry(Some(stop_reason::MAX_FIX_ROUNDS)), (true, false, false));
        assert_eq!(rounds_reset_on_retry(Some(stop_reason::MAX_REVIEW_ROUNDS)), (false, true, false));
        assert_eq!(rounds_reset_on_retry(Some(stop_reason::MAX_CI_ROUNDS)), (false, false, true));
        assert_eq!(rounds_reset_on_retry(Some(stop_reason::INFRA_ERROR)), (false, false, false));
        assert_eq!(rounds_reset_on_retry(None), (false, false, false));
    }

    #[test]
    fn loop_guard_counts_same_code_only() {
        use super::{LoopGuard, loop_guarded};
        use crate::model::Phase;
        let mut guard = LoopGuard::default();
        assert_eq!(guard.visit(Phase::LocalChecks, Some("t1"), "h1"), 1);
        assert_eq!(guard.visit(Phase::LocalChecks, Some("t1"), "h1"), 2);
        assert_eq!(guard.visit(Phase::LocalChecks, Some("t2"), "h1"), 1);
        assert_eq!(guard.visit(Phase::LocalChecks, Some("t1"), "h2"), 1);
        assert_eq!(guard.visit(Phase::Review, Some("t1"), "h1"), 1);
        assert_eq!(guard.visit(Phase::LocalChecks, None, "h1"), 0);
        assert!(loop_guarded(Phase::SyncBase) && !loop_guarded(Phase::Push) && !loop_guarded(Phase::Done));
    }

    #[test]
    fn stale_or_disabled_bench_is_not_reported() {
        use super::bench_is_current;
        assert!(bench_is_current(true, Some("t1"), Some("t1")));
        assert!(!bench_is_current(false, Some("t1"), Some("t1")));
        assert!(!bench_is_current(true, Some("eski"), Some("t1")));
        assert!(!bench_is_current(true, None, None));
    }

    #[test]
    fn claude_account_paths() {
        use super::{claude_config_dir, claude_keychain_service};
        assert_eq!(claude_keychain_service(None), "Claude Code-credentials");
        assert_eq!(claude_keychain_service(Some("bd3e1c2a9f00\n")), "Claude Code-credentials-bd3e1c2a");
        assert_eq!(claude_config_dir("", "/Users/x"), None);
        assert_eq!(claude_config_dir("~/.claude/", "/Users/x"), None);
        assert_eq!(claude_config_dir("~/.claude-alt", "/Users/x").as_deref(), Some("/Users/x/.claude-alt"));
        assert_eq!(claude_config_dir("/opt/c", "/Users/x").as_deref(), Some("/opt/c"));
    }

    #[test]
    fn ref_lock_race_is_detected() {
        use super::is_ref_lock_race;
        assert!(is_ref_lock_race("git fetch: error: cannot lock ref 'refs/remotes/origin/master': is at fb93 but expected 1496"));
        assert!(is_ref_lock_race(" ! 1496c31a..fb93755d  master -> origin/master  (unable to update local ref)"));
        assert!(is_ref_lock_race("fatal: Unable to create '/x/.git/refs/remotes/origin/master.lock': File exists."));
        assert!(!is_ref_lock_race("fatal: couldn't find remote ref feature/yok"));
    }

    #[test]
    fn metrics_line_subtracts_approval_wait() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 10, 19, 10, 0, 0).unwrap();
        let mut job: Job = serde_json::from_value(serde_json::json!({
            "id": "j", "issue_id": "ABC-1", "title": "", "branch": "", "base_branch": "master", "worktree": "",
            "status": "done", "message": "", "logs": [], "mr_url": null, "mr_iid": 7, "ci_status": null,
            "session_id": "", "created_at": "2026-10-19T09:00:00+00:00", "updated_at": "",
            "ci_retried_shas": ["abc"]
        })).unwrap();
        job.metrics.awaiting_since = Some("2026-10-19T09:30:00+00:00".into());
        close_approval_wait(&mut job.metrics, chrono::Utc.with_ymd_and_hms(2026, 10, 19, 9, 50, 0).unwrap());
        assert_eq!(job.metrics.approval_wait_s, 1200);
        assert!(job.metrics.awaiting_since.is_none());
        close_approval_wait(&mut job.metrics, now);
        assert_eq!(job.metrics.approval_wait_s, 1200);
        job.metrics.claude_cost_usd = 2.714;
        let line = metrics_line(&job, "done", now);
        assert_eq!(line["total_min"], 60.0);
        assert_eq!(line["active_min"], 40.0);
        assert_eq!(line["approval_wait_min"], 20.0);
        assert_eq!(line["cost_usd"], 2.71);
        assert_eq!(line["ci_reruns"], 1);
        assert_eq!(line["mr"], 7);
    }
    use super::*;

    #[test]
    fn bench_waived_reads_description_and_comments() {
        let mut issue = Issue { description: "## Kabul\n- Benchmark gerekmez: bu bir arama kuralı değil.".into(), ..Default::default() };
        assert!(bench_waived(&issue));
        issue.description = "Benchmark önce/sonra karnesi MR'a eklenir.".into();
        assert!(!bench_waived(&issue));
        issue.comments.push(IssueComment { author: "alice".into(), created: 0, text: "Bu işte benchmark gerekmiyor.".into() });
        assert!(bench_waived(&issue));
    }

    #[test]
    fn intent_to_add_paths_only_unstaged_adds() {
        assert_eq!(intent_to_add_paths(" A yeni.py\nA  sahnede.py\n M degisen.py\n?? izsiz.py\n"), vec!["yeni.py"]);
    }

    #[test]
    fn claude_usage_parses_windows_and_token() {
        let value: Value = serde_json::from_str(r#"{"five_hour":null,"seven_day":{"utilization":25.0,"resets_at":"2026-11-06T13:59:59+00:00"}}"#).unwrap();
        let usage = parse_claude_usage(&value);
        assert_eq!(usage.five_hour, None);
        assert_eq!(usage.seven_day, Some(UsageWindow { utilization: 25.0, resets_at: Some("2026-11-06T13:59:59+00:00".into()) }));
        assert_eq!(claude_oauth_token(r#"{"claudeAiOauth":{"accessToken":"abc"}}"#).as_deref(), Some("abc"));
        assert_eq!(claude_oauth_token("{}"), None);
        assert_eq!(claude_oauth_token("bozuk"), None);
    }

    const CODEX_USAGE_LINE: &str = r#"{"timestamp":"2026-11-20T07:58:25.293Z","ordinal":21,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":19480,"cached_input_tokens":13440,"cache_write_input_tokens":0,"output_tokens":484,"reasoning_output_tokens":0,"total_tokens":19964},"last_token_usage":{"input_tokens":19480,"cached_input_tokens":13440,"cache_write_input_tokens":0,"output_tokens":484,"reasoning_output_tokens":0,"total_tokens":19964},"last_usage_includes_reasoning":true,"model_context_window":475000},"rate_limits":{"limit_id":"codex","limit_name":null,"primary":{"used_percent":33.0,"window_minutes":300,"resets_at":1795174034},"secondary":{"used_percent":21.0,"window_minutes":10080,"resets_at":1795691969},"credits":{"has_credits":false,"unlimited":false,"balance":"0E-10"},"individual_limit":null,"spend_control_reached":null,"plan_type":"plus","rate_limit_reached_type":null}}}"#;

    #[test]
    fn codex_usage_parses_real_session_windows() {
        let usage = parse_codex_rate_limits(CODEX_USAGE_LINE).unwrap();
        assert_eq!(usage.five_hour, Some(UsageWindow { utilization: 33.0, resets_at: Some("2026-11-20T11:27:14+00:00".into()) }));
        assert_eq!(usage.seven_day, Some(UsageWindow { utilization: 21.0, resets_at: Some("2026-11-26T11:19:29+00:00".into()) }));
        assert_eq!(usage.error, None);
    }

    #[test]
    fn codex_usage_uses_last_valid_line() {
        let last = CODEX_USAGE_LINE.replace("33.0", "48.5").replace("21.0", "29.0");
        let usage = parse_codex_rate_limits(&format!("{}\n{}\n", CODEX_USAGE_LINE, last)).unwrap();
        assert_eq!(usage.five_hour.unwrap().utilization, 48.5);
        assert_eq!(usage.seven_day.unwrap().utilization, 29.0);
    }

    #[test]
    fn codex_usage_skips_broken_and_incomplete_lines() {
        let jsonl = format!("bozuk\n{}\n{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":\"bozuk\"}}}}}}}}\n{{\"payload\":", CODEX_USAGE_LINE);
        assert_eq!(parse_codex_rate_limits(&jsonl), parse_codex_rate_limits(CODEX_USAGE_LINE));
    }

    #[test]
    fn codex_usage_without_rate_limits_is_absent() {
        for jsonl in ["", "bozuk\n{}", r#"{"type":"event_msg","payload":{"type":"token_count","info":{},"rate_limits":null}}"#,
            r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{}}}"#] {
            assert_eq!(parse_codex_rate_limits(jsonl), None);
        }
        let wrong_event = CODEX_USAGE_LINE.replace("event_msg", "response_item");
        let wrong_payload = CODEX_USAGE_LINE.replace("token_count", "agent_message");
        assert_eq!(parse_codex_rate_limits(&wrong_event), None);
        assert_eq!(parse_codex_rate_limits(&wrong_payload), None);
    }

    #[test]
    fn codex_usage_matches_window_minutes_before_names() {
        let reversed = CODEX_USAGE_LINE.replace("\"window_minutes\":300", "\"window_minutes\":10080")
            .replace("\"window_minutes\":10080,\"resets_at\":1795691969", "\"window_minutes\":300,\"resets_at\":1795691969");
        let usage = parse_codex_rate_limits(&reversed).unwrap();
        assert_eq!(usage.five_hour.unwrap().utilization, 21.0);
        assert_eq!(usage.seven_day.unwrap().utilization, 33.0);
    }

    #[test]
    fn codex_usage_without_window_minutes_uses_names() {
        let fallback = CODEX_USAGE_LINE.replace(",\"window_minutes\":300", "").replace(",\"window_minutes\":10080", "");
        assert_eq!(parse_codex_rate_limits(&fallback), parse_codex_rate_limits(CODEX_USAGE_LINE));
        let unknown = CODEX_USAGE_LINE.replace("\"window_minutes\":300", "\"window_minutes\":60")
            .replace("\"window_minutes\":10080", "\"window_minutes\":1440");
        assert_eq!(parse_codex_rate_limits(&unknown), None);
    }

    #[test]
    fn codex_usage_invalid_reset_time_does_not_panic() {
        let invalid = CODEX_USAGE_LINE.replace("1795174034", "9223372036854775807");
        let usage = parse_codex_rate_limits(&invalid).unwrap();
        assert_eq!(usage.five_hour.unwrap(), UsageWindow { utilization: 33.0, resets_at: None });
    }
    use serde_json::json;

    fn issue() -> Issue {
        Issue { id: "ABC-572".into(), summary: "Sepet sayfası düzeltmeleri".into(), description: String::new(),
            project: "ABC".into(), kind: "Bug".into(), state: "Open".into(), url: "https://yt/issue/ABC-572".into(), updated: 0, mr_url: None, mr_state: None, mr_iid: None, mr_pipeline: None, mr_merge_status: None, mr_primary: false, comments: Vec::new(), open_dependencies: Vec::new(), auto_start_block: None }
    }

    #[test]
    fn issue_comments_keep_human_comments_in_order() {
        let raw = json!([
            {"text": "Kod denetimi: migration 087 var", "created": 2000, "deleted": false, "author": {"login": "alice"}},
            {"text": "**Önerilen kapsam**\nYalnız göreli tarih", "created": 1000, "deleted": false, "author": {"login": "alice"}},
            {"text": "Merge request açıldı: https://gl/mr/245", "created": 3000, "deleted": false, "author": {"login": "bob"}},
            {"text": "master dalına birleştirildi (pipeline 1012)", "created": 4000, "deleted": false, "author": {"login": "gitlab"}},
            {"text": "recall@10 ...\nMR: x\nÖlçüm Slipway'in ayrık benchmark yığınında koşuldu (...)", "created": 5000, "deleted": false, "author": {"login": "bob"}},
            {"text": "recall@10 ...\nMR: y\nÖlçüm Slipway'in ayrık benchmark yığınında koşuldu (...)", "created": 5500, "deleted": false, "author": {"login": "bob"}},
            {"text": "Ölçüm sonucu bizce ayrık benchmark yığınında koşuldu gibi duruyor", "created": 5600, "deleted": true, "author": {"login": "alice"}},
            {"text": "silinen", "created": 6000, "deleted": true, "author": {"login": "alice"}},
            {"text": "  ", "created": 7000, "deleted": false, "author": {"login": "alice"}},
            {"text": "Bunu da ekleyelim", "created": 8000, "deleted": false, "author": {"login": "bob"}}
        ]);
        let comments = issue_comments(&raw);
        let texts: Vec<&str> = comments.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["**Önerilen kapsam**\nYalnız göreli tarih", "Kod denetimi: migration 087 var", "Bunu da ekleyelim"]);
        assert_eq!(comments[0].author, "alice");
        assert!(issue_comments(&Value::Null).is_empty());
    }

    #[test]
    fn comments_block_drops_oldest_when_over_limit() {
        assert!(comments_block(&[], 1000, "Slipway").contains("yorum yok"));
        assert!(comments_block(&[], 1000, "Slipway").contains("(Slipway yorumları"));
        let c = |t: &str, at: i64| IssueComment { author: "alice".into(), created: at, text: t.into() };
        let all = comments_block(&[c("eski", 1), c("yeni", 2)], 1000, "Slipway");
        assert!(all.contains("YOUTRACK YORUMLARI") && all.contains("en yeni yorum geçerlidir"));
        assert!(all.find("eski").unwrap() < all.find("yeni").unwrap());
        assert!(!all.contains("çıkarıldı"));
        let tight = comments_block(&[c(&"a".repeat(50), 1), c("yeni", 2)], 40, "Slipway");
        assert!(tight.contains("yeni") && !tight.contains(&"a".repeat(50)) && tight.contains("(1 eski yorum sığmadığı için çıkarıldı)"));
        let long = comments_block(&[c(&format!("{}SON", "x".repeat(100)), 1)], 20, "Slipway");
        assert!(long.contains("SON") && !long.contains("çıkarıldı"));
    }

    #[test]
    fn commit_title_regex_accepts_team_format() {
        assert!(commit_title_valid("fix(cart): sepet stok sekmesiyle açılır (ABC-572)", "ABC-572"));
        assert!(commit_title_valid("feat(catalog): ürün listesi müşteriye paylaşılır (ABC-12)", "ABC-12"));
    }

    #[test]
    fn rejects_wrong_issue_emoji_attribution_and_length() {
        assert!(!commit_title_valid("fix(cart): sepet düzeltildi (ABC-571)", "ABC-572"));
        assert!(!commit_title_valid("fix: sepet düzeltildi (ABC-572)", "ABC-572"));
        assert!(!commit_title_valid("fix(cart): sepet 🤖 (ABC-572)", "ABC-572"));
        assert!(!commit_title_valid("fix(cart): Claude ile düzeltildi (ABC-572)", "ABC-572"));
        let long = format!("fix(cart): {} (ABC-572)", "a".repeat(120));
        assert!(!commit_title_valid(&long, "ABC-572"));
    }

    #[test]
    fn fallback_title_uses_scope_guess() {
        let scope = scope_guess(&["backend/app/modules/orders/router.py".into(), "frontend/src/features/cart/CartItem.tsx".into(), "frontend/src/features/cart/x.ts".into()]);
        assert_eq!(scope, "cart");
        assert_eq!(scope_guess(&["docs/plan/x.md".into()]), "docs");
        assert_eq!(scope_guess(&["backend/app/modules/catalog/service.py".into(), "docs/x.md".into()]), "catalog");
        let title = fallback_commit_title(&issue(), &scope);
        assert!(commit_title_valid(&title, "ABC-572"), "{}", title);
        let mut long_issue = issue();
        long_issue.summary = "Ödeme: İptal'e basınca kart provizyonu ve kargo kaydı da kesilsin, yarım sipariş tutarı iade edilsin".into();
        let t = fallback_commit_title(&long_issue, "checkout");
        assert!(t.contains("kargo kaydı da kesilsin (ABC-572)") || !t.contains(" k (ABC"), "{}", t);
        assert!(commit_title_valid("fix(search): İptal'de kart provizyonu kalkar, kargo kaydı kesilir, yarım sipariş tutarı iade (ABC-572)", "ABC-572"));
    }

    #[test]
    fn sanitize_body_strips_attribution_lines() {
        let body = "Neden böyle.\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n🤖 Generated with Claude Code\nRefs ABC-572.";
        let clean = sanitize_commit_body(body);
        assert_eq!(clean, "Neden böyle.\n\nRefs ABC-572.");
    }

    #[test]
    fn commit_message_appends_refs_and_ci_note() {
        let report = ClaudeReport { commit_title: "fix(cart): sepet düzeltildi (ABC-572)".into(), commit_body: "Sebep.".into(), ..Default::default() };
        let msg = commit_message(&report, &issue(), "cart", 2);
        assert!(msg.starts_with("fix(cart): sepet düzeltildi (ABC-572)\n\nSebep."));
        assert!(msg.contains("CI düzeltme turu 2."));
        assert!(msg.ends_with("Refs ABC-572."));
    }

    /// A5 incelemesi: profil taşımasından önceki davranışlar korunur (CI notu işareti, migration kararı, kök kova ağırlığı).
    #[test]
    fn profile_move_keeps_legacy_commit_migration_and_scope_rules() {
        let report = ClaudeReport { commit_title: "fix(cart): sepet düzeltildi (ABC-572)".into(), commit_body: "CI düzeltmesi: lint onarıldı.".into(), ..Default::default() };
        let msg = commit_message(&report, &issue(), "cart", 2);
        assert!(!msg.contains("CI düzeltme turu 2."), "gövde zaten CI düzeltmesini anıyor: {}", msg);
        let generic = ProjectProfile::generic();
        let msg = commit_message_profile(&generic, &report, &issue(), "x", 1);
        assert!(msg.contains("CI fix round 1."));
        assert!(is_new_migration("backend/alembic/versions/merge_heads.py", "??"), "adı rakamla başlamayan yeni migration da sayılır");
        assert!(!is_new_migration("backend/alembic/versions/README", "??"));
        assert!(!is_new_migration("backend/alembic/versions/merge_heads.py", " M"));
        assert_eq!(migration_number("backend/alembic/versions/merge_heads.py"), None);
        let paths: Vec<String> = ["infra/a.tf", "infra/b.tf", "infra/c.tf", "infra/d.tf", "infra/e.tf", "tools/x.py"].iter().map(|s| s.to_string()).collect();
        assert_eq!(scope_guess(&paths), "tools", "kökteki genel kova (infra) ağırlık 1, modül 10");
    }

    #[test]
    fn report_parsed_from_structured_output() {
        let value = json!({"status":"done","files":["a.py"],"commit_title":"fix(x): y (ABC-1)","commit_body":"","mr":{"what":"w","tests_run":[],"red_evidence":null,"notes":"","out_of_scope":[]},"migration_added":false,"magnet_files":[],"new_env_vars":[],"prompt_text_touched":false});
        let report = extract_report(Some(&value), "").unwrap();
        assert_eq!(report.files, vec!["a.py"]);
    }

    #[test]
    fn report_parsed_from_fenced_block() {
        let text = "Özet.\n```json\n{\"status\":\"done\",\"files\":[\"b.ts\"],\"commit_title\":\"t\",\"commit_body\":\"\",\"mr\":{\"what\":\"w\"}}\n```\n";
        let report = extract_report(None, text).unwrap();
        assert_eq!(report.files, vec!["b.ts"]);
        assert_eq!(report.mr.what, "w");
    }

    #[test]
    fn report_missing_returns_err() {
        assert!(extract_report(None, "sadece metin").is_err());
    }

    #[test]
    fn validate_report_flags_blocked_and_empty_files() {
        let report = ClaudeReport { status: "blocked".into(), ..Default::default() };
        let problems = validate_report(&report, "ABC-1");
        assert!(problems.iter().any(|p| p.contains("Claude durumu")));
        assert!(problems.iter().any(|p| p.contains("files listesi boş")));
        let report = ClaudeReport { status: "done".into(), files: vec!["../x".into()], commit_title: "fix(a): b (ABC-1)".into(), ..Default::default() };
        assert!(validate_report(&report, "ABC-1").iter().any(|p| p.contains("güvensiz yol")));
    }

    #[test]
    fn staging_plan_separates_listed_unlisted_artifacts_and_missing() {
        let raw = " M frontend/src/a.ts\0?? backend/tests/new_test.py\0R  new.py\0old.py\0D  gone.py\0?? backend/app/__pycache__/x.pyc\0";
        let entries = parse_porcelain(raw);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[2], StatusEntry { code: "R ".into(), path: "new.py".into(), orig: Some("old.py".into()) });
        let listed = vec!["frontend/src/a.ts".to_string(), "new.py".into(), "old.py".into(), "ghost.py".into()];
        let plan = staging_plan(&listed, &entries);
        assert_eq!(plan.to_stage, vec!["frontend/src/a.ts", "new.py", "old.py"]);
        assert_eq!(plan.unlisted, vec!["backend/tests/new_test.py", "gone.py"]);
        assert_eq!(plan.missing, vec!["ghost.py"]);
        assert_eq!(plan.ignored, vec!["backend/app/__pycache__/x.pyc"]);
    }

    #[test]
    fn merge_keeps_only_paths_that_differ_from_merge_head() {
        let raw = "M  .gitlab-ci.yml\0A  backend/alembic/versions/101_x.py\0UU backend/app/a.py\0M  backend/app/b.py\0?? backend/tests/t.py\0";
        let entries = parse_porcelain(raw);
        let own: HashSet<String> = ["backend/app/b.py".to_string()].into_iter().collect();
        let paths: Vec<String> = entries_owned_by_job(&entries, &own).into_iter().map(|e| e.path).collect();
        assert_eq!(paths, vec!["backend/app/a.py", "backend/app/b.py", "backend/tests/t.py"]);
    }

    #[test]
    fn merge_side_files_reverted_to_base_are_staged() {
        // labels.yml: birleşme iki etiketi stage etti (X=M), Claude taban haline döndürdü (Y=M), MERGE_HEAD ile aynı.
        let raw = "MM backend/app/modules/shipping/labels.yml\0M  backend/requirements.txt\0MM backend/app/b.py\0";
        let entries = parse_porcelain(raw);
        let own: HashSet<String> = ["backend/app/b.py".to_string()].into_iter().collect();
        assert_eq!(merge_side_unstaged(&entries, &own), vec!["backend/app/modules/shipping/labels.yml"]);
    }

    #[test]
    fn rejects_unsafe_paths() {
        assert!(safe_rel_path("backend/app/x.py"));
        assert!(!safe_rel_path("../x"));
        assert!(!safe_rel_path("/abs/x"));
        assert!(!safe_rel_path(".git/config"));
        assert!(!safe_rel_path("a/../b"));
    }

    #[test]
    fn review_unread_lists_changed_files_the_reviewer_skipped() {
        let changed: Vec<String> = ["backend/a.py", "backend/b.py", "frontend/package-lock.json", "docs/x.png"].iter().map(|s| s.to_string()).collect();
        let reviewed: Vec<String> = ["/wt/ABC-1/backend/a.py".into(), "./docs/y.md".into()].to_vec();
        assert_eq!(review_unread(&changed, &reviewed), vec!["backend/b.py".to_string()]);
        assert!(review_unread(&changed, &["backend/a.py".into(), "backend/b.py".into()]).is_empty());
        // İnceleyici diff'i göremeyip hiçbir dosya bildirmezse hepsi okunmamış sayılır.
        assert_eq!(review_unread(&changed, &[]).len(), 2);
    }

    #[test]
    fn magnet_migration_and_secret_detection() {
        let globs = ProjectProfile::sample().magnet_stop_globs;
        assert!(default_magnet_stop_globs().is_empty(), "generic profile has no magnet files");
        assert!(is_magnet_stop("backend/app/modules/payments/service.py", &globs));
        assert!(is_magnet_stop("backend/app/modules/payments/prompts.py", &globs));
        assert!(is_magnet_stop("backend/docker-compose.prod.yml", &globs));
        assert!(is_magnet_stop("backend/Dockerfile.ci", &globs));
        assert!(is_magnet_stop(".gitlab-ci.yml", &globs));
        assert!(!is_magnet_stop("backend/app/modules/payments/router.py", &globs));
        assert!(!is_magnet_stop("backend/app/core/settings.py", &globs));
        assert!(is_magnet_note("backend/app/core/logging.py") && is_magnet_note("backend/app/core/settings.py"));
        assert!(!is_magnet_note("backend/app/modules/payments/refund_policy.py"));
        assert!(is_new_migration("backend/alembic/versions/100_x.py", "??"));
        assert!(!is_new_migration("backend/alembic/versions/099_x.py", " M"));
        assert!(is_secret_file("backend/.env.test"));
        assert!(!is_secret_file("backend/.env.example"));
        assert!(is_secret_file("certs/server.pem"));
    }

    #[test]
    fn check_outcome_passes_on_only_preexisting() {
        let summary = CheckSummary { ok: true, failed_tests: vec![FailedTest { classification: "pre-existing".into(), ..Default::default() }], ..Default::default() };
        assert_eq!(check_outcome(&summary), CheckOutcome::Pass);
    }

    #[test]
    fn check_outcome_fails_on_related() {
        let summary = CheckSummary { ok: false, failed_tests: vec![
            FailedTest { name: "a".into(), classification: "pre-existing".into(), ..Default::default() },
            FailedTest { name: "b".into(), classification: "related".into(), related: Some(true), ..Default::default() },
        ], ..Default::default() };
        match check_outcome(&summary) { CheckOutcome::Related(list) => assert_eq!(list.len(), 1), other => panic!("{:?}", other) }
    }

    #[test]
    fn check_outcome_step_failure_without_tests_is_related() {
        let summary = CheckSummary { ok: false, steps: vec![CheckStep { name: "frontend-tsc".into(), ok: false, summary: "3 hata".into(), ..Default::default() }], ..Default::default() };
        match check_outcome(&summary) { CheckOutcome::Related(list) => assert_eq!(list[0].step, "frontend-tsc"), other => panic!("{:?}", other) }
    }

    #[test]
    fn infra_error_is_not_fix_round() {
        let summary = CheckSummary { ok: false, infra_error: true, infra_message: Some("Docker kapalı".into()), ..Default::default() };
        assert_eq!(check_outcome(&summary), CheckOutcome::Infra("Docker kapalı".into()));
    }

    #[test]
    fn mr_description_has_sections_and_no_ai_mention() {
        let report = ClaudeReport { mr: MrSections { what: "Sepet stok sekmesiyle açılır.".into(), ..Default::default() }, ..Default::default() };
        let run = EvidenceRun { round: "local-1".into(), summary: CheckSummary { steps: vec![
            CheckStep { name: "backend-unit".into(), ok: true, summary: "1613 passed".into(), ..Default::default() },
            CheckStep { name: "baseline-frontend".into(), ok: false, summary: "düşen test var".into(), ..Default::default() },
        ], ..Default::default() }, at: String::new() };
        let text = mr_description(&issue(), &report, &[run], "master", 120, &[], &[], 400);
        for heading in ["## Ne yapıldı", "## Test kanıtı", "## Kırmızı kanıt", "## Not", "## Hassas alan beyanı"] {
            assert!(text.contains(heading), "{}", heading);
        }
        assert!(text.contains("Migration yok"));
        assert!(text.contains("1613 passed"));
        assert!(!text.contains("baseline-frontend"));
        assert!(!text.to_lowercase().contains("claude"));
    }

    #[test]
    fn magnet_reason_points_to_notes_instead_of_repeating_them() {
        let notes = "settings.py: ayarlar karışıma taşındı, uzun gerekçe metni";
        let report = ClaudeReport { mr: MrSections { notes: notes.into(), ..Default::default() }, ..Default::default() };
        let text = mr_description(&issue(), &report, &[], "master", 10, &["backend/app/core/settings.py".into()], &[], 400);
        assert_eq!(text.matches(notes).count(), 1);
        assert!(text.contains("- [x] Mıknatıs dosyaya dokunuldu → gerekçe: bkz. Not"));
        let untouched = mr_description(&issue(), &report, &[], "master", 10, &[], &[], 400);
        assert!(untouched.contains("- [ ] Mıknatıs dosyaya dokunuldu → gerekçe: -"));
    }

    #[test]
    fn rule_evidence_renders_lines_the_ci_guard_reads() {
        let exempt = RuleEvidence { exempt: Some("fiyat senkronu kararı, arama yolu değişmez".into()), ..Default::default() };
        let report = ClaudeReport { rule_evidence: Some(exempt), ..Default::default() };
        let text = mr_description(&issue(), &report, &[], "master", 10, &[], &[], 400);
        assert!(text.starts_with("## Karne kanıtı\n\n- Muaf: fiyat senkronu kararı, arama yolu değişmez\n\n## Ne yapıldı"));
        let measured = RuleEvidence { case: Some("arama-indirimli-urun".into()), before_after: Some("recall@10 0.61 → 0.66".into()), exempt: Some("—".into()) };
        let section = rule_evidence_section(Some(&measured)).unwrap();
        assert!(section.contains("- Vaka: arama-indirimli-urun\n- Karne önce → sonra: recall@10 0.61 → 0.66") && !section.contains("Muaf"));
        assert!(rule_evidence_section(Some(&RuleEvidence { case: Some(" `___` ".into()), ..Default::default() })).is_none());
        assert!(!mr_description(&issue(), &ClaudeReport::default(), &[], "master", 10, &[], &[], 400).contains("Karne kanıtı"));
    }

    #[test]
    fn pipeline_status_mapping() {
        assert_eq!(pipeline_status_class("running"), PipelineClass::Running);
        assert_eq!(pipeline_status_class("success"), PipelineClass::Success);
        assert_eq!(pipeline_status_class("waiting_for_resource"), PipelineClass::Pending);
        assert_eq!(pipeline_status_class("canceled"), PipelineClass::Canceled);
    }

    #[test]
    fn select_failed_jobs_ignores_allow_failure() {
        let jobs = vec![
            json!({"id":1,"name":"backend-unit","stage":"test","status":"failed","allow_failure":false,"web_url":"u1"}),
            json!({"id":2,"name":"frontend-dep-audit","stage":"test","status":"failed","allow_failure":true,"web_url":"u2"}),
            json!({"id":3,"name":"crlf-check","stage":"test","status":"success","allow_failure":false,"web_url":"u3"}),
        ];
        let (blocking, tolerated) = select_failed_jobs(&jobs);
        assert_eq!(blocking.len(), 1);
        assert_eq!(blocking[0].name, "backend-unit");
        assert_eq!(tolerated.len(), 1);
    }

    #[test]
    fn base_merge_only_on_conflict_or_red() {
        let mr = |merge: &str, conflicts: bool, pipeline: Option<&str>| json!({"state":"opened","detailed_merge_status":merge,
            "has_conflicts":conflicts,"head_pipeline": pipeline.map(|p| json!({"status":p})).unwrap_or(Value::Null)});
        let clean = Some(false);
        // yeşil ve çakışmasız (yerelde de): taban alınmaz
        assert!(!base_merge_needed(true, Some(&mr("mergeable", false, Some("success"))), clean));
        assert!(!base_merge_needed(true, Some(&mr("not_approved", false, Some("success"))), clean));
        // GitLab taban ilerleyince henüz hesaplamadı: yerel sonuca güvenilir
        for status in ["unchecked", "checking", "preparing"] { assert!(!base_merge_needed(true, Some(&mr(status, false, Some("success"))), clean)); }
        // GitLab çakışma diyor: alınır (iki alan da)
        assert!(base_merge_needed(true, Some(&mr("conflict", false, Some("success"))), clean));
        assert!(base_merge_needed(true, Some(&mr("mergeable", true, Some("success"))), clean));
        // eski baş çakışmıyor ama push edilecek yerel commit güncel tabanla çakışıyor: alınır
        assert!(base_merge_needed(true, Some(&mr("mergeable", false, Some("success"))), Some(true)));
        // yerel denetim yapılamadı: temkinli taraf
        assert!(base_merge_needed(true, Some(&mr("mergeable", false, Some("success"))), None));
        // pipeline kırık, koşuyor ya da yok: eski davranış
        for p in [Some("failed"), Some("running"), None] { assert!(base_merge_needed(true, Some(&mr("mergeable", false, p)), clean)); }
        // MR okunamadı ya da ayar kapalı: eski davranış
        assert!(base_merge_needed(true, None, clean));
        assert!(base_merge_needed(false, Some(&mr("mergeable", false, Some("success"))), clean));
        assert_eq!(merge_tree_conflict(Some(0)), Some(false));
        assert_eq!(merge_tree_conflict(Some(1)), Some(true));
        assert_eq!(merge_tree_conflict(Some(128)), None);
        assert_eq!(merge_tree_conflict(None), None);
        let config = crate::model::migrate_v1_to_v2(serde_json::from_str(r#"{"youtrack_url":"https://y"}"#).unwrap());
        assert!(config.flow.base_sync_on_conflict_only);
    }

    fn failed(id: u64, reason: &str) -> FailedJob {
        FailedJob { id, name: format!("job-{}", id), failure_reason: reason.into(), ..Default::default() }
    }

    #[test]
    fn unknown_retry_result_never_reads_as_green() {
        // retry yanıtı okunamadı ama GitLab job'u koşturdu: eski 300 gizli, yeni 305 aynı adla bekliyor, pipeline "failed"
        let watch = RetryWatch { new_ids: vec![], retried: vec![("backend-unit".into(), 300)] };
        let jobs = vec![json!({"id":305,"name":"backend-unit","status":"pending"}), json!({"id":290,"name":"lint","status":"success"})];
        let (blocking, _) = select_failed_jobs(&jobs);
        assert!(blocking.is_empty());
        assert!(ci_retry_not_settled(&jobs, Some(&watch), blocking.is_empty()));
        // aynı adlı ama eski (küçük kimlikli) job yeniden koşu sayılmaz
        assert!(!ci_retry_not_settled(&[json!({"id":250,"name":"backend-unit","status":"running"})], Some(&watch), false));
        // iz varken engelleyici düşüş yok ama başka job bitmemiş: yine yeşil verilmez
        assert!(ci_retry_not_settled(&[json!({"id":310,"name":"frontend-check","status":"running"})], Some(&watch), true));
        // yeni job da düştü: yerleşmiş düşüş
        assert!(!ci_retry_not_settled(&[json!({"id":305,"name":"backend-unit","status":"failed"})], Some(&watch), false));
    }

    #[test]
    fn explicit_retry_grants_one_more_infra_rerun() {
        let mut shas = vec!["abc".to_string(), "old".to_string()];
        let infra = Some(stop_reason::INFRA_ERROR);
        let ci = Some("watch_ci");
        // kendiliğinden sürdürme hak vermez
        assert!(!grant_ci_rerun_on_retry(&mut shas, Some("abc"), infra, ci, true, true));
        // başka sebeple duran iş hak almaz
        assert!(!grant_ci_rerun_on_retry(&mut shas, Some("abc"), Some(stop_reason::CLAUDE_BLOCKED), ci, true, false));
        // CI dışı infra_error (yerel kontrol, ön kontrol, Claude ortamı) hak vermez; job.pipeline eski sha taşısa da
        for phase in [Some("local_checks"), Some("code"), Some("bench"), None] {
            assert!(!grant_ci_rerun_on_retry(&mut shas, Some("abc"), infra, phase, true, false));
        }
        // ayar kapalıyken hak verilmez (eski sınırlar: tam pipeline bir kez, Claude engelinde üç)
        assert!(!grant_ci_rerun_on_retry(&mut shas, Some("abc"), infra, ci, false, false));
        assert_eq!(shas.len(), 2);
        // kullanıcı açıkça yeniden denedi, durma CI izlemesinden: o commit'in hakkı yenilenir, diğerleri kalır
        assert!(grant_ci_rerun_on_retry(&mut shas, Some("abc"), infra, ci, true, false));
        assert_eq!(shas, vec!["old".to_string()]);
        assert!(ci_retry_on_failure(true, true, shas.iter().filter(|s| *s == "abc").count()));
        // hak zaten varsa ya da pipeline bilinmiyorsa değişiklik yok
        assert!(!grant_ci_rerun_on_retry(&mut shas, Some("abc"), infra, ci, true, false));
        assert!(!grant_ci_rerun_on_retry(&mut shas, None, infra, ci, true, false));
    }

    #[test]
    fn partial_job_retry_does_not_hang() {
        // A (100) yeniden koştu (yeni 101), B (200) reddedildi: yalnız 101 beklenir
        let attempts = vec![JobRetry::Retried { old: 100, new: 101 }, JobRetry::Rejected { old: 200, error: "403".into() }];
        let RetryNext::Watch(watched) = ci_retry_next(&attempts) else { panic!("izlenmeli") };
        assert_eq!(watched, vec![101]);
        let watch = RetryWatch { new_ids: watched, retried: vec![("a".into(), 100), ("b".into(), 200)] };
        // 101 koşarken pipeline "failed" görünse de beklenir
        assert!(ci_retry_not_settled(&[json!({"id":101,"name":"a","status":"running"}), json!({"id":200,"name":"b","status":"failed"})], Some(&watch), false));
        // 101 bitti, 200 hâlâ düşük: yerleşmiş düşüş, akış sonraki adıma geçer (eski kodda 200 izleniyordu, döngü dönüyordu)
        assert!(!ci_retry_not_settled(&[json!({"id":101,"name":"a","status":"success"}), json!({"id":200,"name":"b","status":"failed"})], Some(&watch), false));
        assert!(!ci_retry_not_settled(&[json!({"id":101,"name":"a","status":"failed"}), json!({"id":200,"name":"b","status":"failed"})], Some(&watch), false));
        // hepsi kesin reddedildi: eski yol; belirsizlikte yeni pipeline açılmaz
        assert_eq!(ci_retry_next(&[JobRetry::Rejected { old: 1, error: "403".into() }]), RetryNext::RerunPipeline);
        assert_eq!(ci_retry_next(&[JobRetry::Unknown { old: 1, error: "timeout".into() }]), RetryNext::Watch(vec![]));
        assert_eq!(ci_retry_next(&[JobRetry::Unknown { old: 1, error: "x".into() }, JobRetry::Rejected { old: 2, error: "403".into() }]), RetryNext::Watch(vec![]));
        assert_eq!(ci_retry_next(&[]), RetryNext::Nothing);
    }

    #[test]
    fn ci_failure_reason_classification() {
        for reason in ["runner_system_failure", "stuck_or_timeout_failure", "scheduler_failure", "data_integrity_failure",
            "api_failure", "unknown_failure", "job_execution_timeout",
            "stuck_pending_no_matching_runners", "stuck_pending_with_matching_runners", "no_updates_running", "no_updates_canceling",
            "server_timeout_running", "server_timeout_canceling", "job_execution_server_timeout",
            "runner_interrupted", "runner_external_dependency_failure", "stale_schedule", "job_router_failure"] {
            assert!(ci_failure_is_infra(reason), "{}", reason);
        }
        for reason in ["script_failure", "missing_dependency_failure", "runner_unsupported", "", "runner_configuration_error",
            "no_matching_runner", "ci_quota_exceeded", "user_blocked", "builds_disabled", "archived_failure", "project_deleted",
            "trace_size_exceeded", "unmet_prerequisites", "job_token_expired", "rules_parse_failure"] {
            assert!(!ci_failure_is_infra(reason), "{}", reason);
        }
        // Gerçek veri: bir MR pipeline'ında dört job runner bulamadı, 2 saat sonra
        // `stuck_pending_no_matching_runners` ile düştü; log boş, başlamadı. Hepsi altyapı: yeniden koşu, Claude turu yok.
        let stuck = vec![
            json!({"id":10729,"name":"youtrack-in-review","stage":"test","status":"failed","allow_failure":true,"failure_reason":"stuck_pending_no_matching_runners"}),
            json!({"id":10728,"name":"rule-evidence-check","stage":"test","status":"failed","allow_failure":false,"failure_reason":"stuck_pending_no_matching_runners"}),
            json!({"id":10727,"name":"crlf-check","stage":"test","status":"failed","allow_failure":false,"failure_reason":"stuck_pending_no_matching_runners"}),
            json!({"id":10726,"name":"contract-drift","stage":"test","status":"failed","allow_failure":false,"failure_reason":"stuck_pending_no_matching_runners"}),
        ];
        let (blocking, tolerated) = select_failed_jobs(&stuck);
        assert_eq!((blocking.len(), tolerated.len()), (3, 1));
        assert!(ci_failures_all_infra(&blocking, &[]));
        // Biri kod hatasıysa yeniden koşu boş: Claude turuna gider.
        assert!(!ci_failures_all_infra(&[failed(1, "stuck_pending_no_matching_runners"), failed(2, "script_failure")], &[]));
        // Sebebi boş ve logu boş job altyapı sayılmaz.
        assert!(!ci_trace_is_infra(""));
        assert!(!ci_failures_all_infra(&[failed(3, "")], &[(3, String::new())]));
        // Gerçek veri: contract-drift ve backend-integration job'larının hepsi script_failure.
        let jobs = vec![
            json!({"id":10225,"name":"contract-drift","stage":"test","status":"failed","allow_failure":false,"failure_reason":"script_failure"}),
            json!({"id":9909,"name":"backend-integration","stage":"test","status":"canceled","allow_failure":false,"failure_reason":null}),
        ];
        let (blocking, _) = select_failed_jobs(&jobs);
        assert_eq!(blocking[0].failure_reason, "script_failure");
        assert!(!ci_failures_all_infra(&blocking, &[]));
        // #944 frontend-check job_execution_timeout: tek job, altyapı.
        assert!(ci_failures_all_infra(&[failed(5506, "job_execution_timeout")], &[]));
    }

    #[test]
    fn ci_failures_all_infra_needs_every_job() {
        assert!(!ci_failures_all_infra(&[], &[]));
        assert!(ci_failures_all_infra(&[failed(1, "runner_system_failure"), failed(2, "api_failure")], &[]));
        // biri kod hatası: yeniden koşu boş
        assert!(!ci_failures_all_infra(&[failed(1, "runner_system_failure"), failed(2, "script_failure")], &[]));
        // sebep boşsa log kuyruğu; logu yoksa altyapı sayılmaz
        let tail = "Running after_script\nERROR: Job failed (system failure): Error response from daemon: no such container";
        assert!(ci_failures_all_infra(&[failed(3, "")], &[(3, tail.into())]));
        assert!(!ci_failures_all_infra(&[failed(3, "")], &[(4, tail.into())]));
        assert!(!ci_failures_all_infra(&[failed(3, "")], &[(3, "FAILED tests/test_x.py::test_y - AssertionError\nERROR: Job failed: exit code 1".into())]));
    }

    #[test]
    fn ci_retry_decisions() {
        // yeni davranış: yalnız altyapı, commit başına bir kez
        assert!(ci_retry_on_failure(true, true, 0));
        assert!(!ci_retry_on_failure(true, true, 1));
        assert!(!ci_retry_on_failure(true, false, 0));
        // ayar kapalı: eski davranış, sebebe bakmadan ilk kırılmada
        assert!(ci_retry_on_failure(false, false, 0));
        assert!(!ci_retry_on_failure(false, false, 1));
        // Claude "ilgisiz/kararsız" dedi: kod hatasında koşu yok, eski davranışta üçe kadar
        assert!(!ci_rerun_after_blocked(true, false, 0));
        assert!(ci_rerun_after_blocked(true, true, 0));
        assert!(!ci_rerun_after_blocked(true, true, 1));
        assert!(ci_rerun_after_blocked(false, false, 2));
        assert!(!ci_rerun_after_blocked(false, false, 3));
        // yeniden koşturulan job eski kimliğiyle duruyorsa ikinci düşüş sayılmaz
        // pipeline hâlâ "failed" ama yeniden koşan job beklemede: yeşil sayılmaz, beklenir
        let known = RetryWatch { new_ids: vec![9], retried: vec![("x".into(), 3)] };
        let pending = vec![json!({"id":9,"name":"x","status":"pending"}), json!({"id":5,"name":"q","status":"manual"})];
        assert!(ci_retry_not_settled(&pending, Some(&known), false));
        // düşen engelleyici varken izlenmeyen bitmemiş job beklemeye yol açmaz
        assert!(!ci_retry_not_settled(&[json!({"id":4,"name":"y","status":"running"})], Some(&known), false));
        // iz yoksa hiç bekletmez
        assert!(!ci_retry_not_settled(&pending, None, true));
        // eski config.json alan taşımaz: açık yüklenir
        let config = crate::model::migrate_v1_to_v2(serde_json::from_str(r#"{"youtrack_url":"https://y"}"#).unwrap());
        assert!(config.flow.ci_retry_infra_only);
    }

    #[test]
    fn retry_response_scope_error_has_no_permission() {
        assert_eq!(classify_retry_response(Some(403), r#"{"error":"insufficient_granular_scope"}"#), RetryResponse::NoPermission);
        assert_eq!(classify_retry_response(Some(400), "insufficient_scope"), RetryResponse::NoPermission);
        assert_eq!(classify_retry_response(Some(400), "insufficient_granular_scope"), RetryResponse::NoPermission);
        assert_eq!(classify_retry_response(Some(403), "Forbidden"), RetryResponse::Rejected);
    }

    #[test]
    fn retry_response_success_ignores_body_words() {
        assert_eq!(classify_retry_response(Some(201), r#"{"id":5,"commit":{"message":"insufficient_scope düzeltildi"}}"#), RetryResponse::Ok);
        assert_eq!(classify_retry_response(Some(200), "insufficient_granular_scope"), RetryResponse::Ok);
        assert!(!pipeline_create_denied(201, "insufficient_scope"));
    }

    #[test]
    fn plain_forbidden_job_retry_is_rejected_and_others_continue() {
        assert_eq!(classify_retry_response(Some(403), r#"{"message":"403 Forbidden - Job is not retryable"}"#), RetryResponse::Rejected);
        assert_eq!(classify_retry_response(Some(403), r#"{"error":"insufficient_scope"}"#), RetryResponse::NoPermission);
        let rejected = JobRetry::Rejected { old: 1, error: "HTTP 403 Job is not retryable".into() };
        assert_eq!(ci_retry_next(&[rejected.clone(), JobRetry::Retried { old: 2, new: 3 }]), RetryNext::Watch(vec![3]));
        assert_eq!(ci_retry_next(&[rejected]), RetryNext::RerunPipeline);
    }

    #[test]
    fn pipeline_create_denial_keeps_plain_forbidden() {
        assert!(pipeline_create_denied(403, "Forbidden"));
        assert!(pipeline_create_denied(401, ""));
        assert!(pipeline_create_denied(400, "insufficient_scope"));
        assert!(!pipeline_create_denied(400, "bad request"));
        assert!(!pipeline_create_denied(500, ""));
    }

    #[test]
    fn pipeline_rerun_denial_stops_only_when_infra_only() {
        assert_eq!(pipeline_rerun_denied(true), PipelineDenied::Stop);
        assert_eq!(pipeline_rerun_denied(false), PipelineDenied::FixRound);
    }

    #[test]
    fn retry_response_unauthorized_has_no_permission() {
        assert_eq!(classify_retry_response(Some(401), ""), RetryResponse::NoPermission);
    }

    #[test]
    fn retry_response_other_client_error_is_rejected() {
        assert_eq!(classify_retry_response(Some(400), "bad request"), RetryResponse::Rejected);
        assert_eq!(classify_retry_response(Some(201), ""), RetryResponse::Ok);
    }

    #[test]
    fn retry_response_server_error_is_unknown() {
        assert_eq!(classify_retry_response(Some(500), "server error"), RetryResponse::Unknown);
    }

    #[test]
    fn retry_response_network_error_is_unknown() {
        assert_eq!(classify_retry_response(None, "network error"), RetryResponse::Unknown);
    }

    #[test]
    fn job_retry_no_permission_uses_pipeline_fallback() {
        let denied = JobRetry::NoPermission { old: 1, error: "403".into() };
        assert_eq!(ci_retry_next(&[denied.clone()]), RetryNext::RerunPipeline);
        assert_eq!(ci_retry_next(&[JobRetry::Rejected { old: 2, error: "400".into() }, denied.clone()]), RetryNext::RerunPipeline);
        assert_eq!(ci_retry_next(&[JobRetry::Retried { old: 2, new: 3 }, denied]), RetryNext::RerunPipeline);
    }

    #[test]
    fn ci_fix_skips_same_pipeline_running() {
        for status in ["created", "waiting_for_resource", "preparing", "pending", "running", "scheduled", "manual"] {
            assert_eq!(ci_fix_gate(12, "abc", Some("abc"), Some((12, status))), CiFixGate::PipelineMoved);
        }
    }

    #[test]
    fn ci_fix_skips_same_pipeline_success() {
        assert_eq!(ci_fix_gate(12, "abc", Some("abc"), Some((12, "success"))), CiFixGate::PipelineMoved);
    }

    #[test]
    fn ci_fix_skips_newer_pipeline() {
        assert_eq!(ci_fix_gate(12, "abc", Some("abc"), Some((13, "failed"))), CiFixGate::PipelineMoved);
    }

    #[test]
    fn ci_fix_keeps_same_pipeline_failed() {
        assert_eq!(ci_fix_gate(12, "abc", Some("abc"), Some((12, "failed"))), CiFixGate::Open);
    }

    #[test]
    fn ci_fix_skips_canceled_canceling_skipped() {
        for status in ["canceled", "canceling", "skipped"] {
            assert_eq!(ci_fix_gate(12, "abc", Some("abc"), Some((12, status))), CiFixGate::PipelineMoved);
        }
    }

    #[test]
    fn ci_fix_keeps_unavailable_pipeline() {
        assert_eq!(ci_fix_gate(12, "abc", Some("abc"), None), CiFixGate::Open);
        assert_eq!(ci_fix_gate(12, "abc", None, None), CiFixGate::Open);
    }

    #[test]
    fn ci_fix_skips_moved_mr_head() {
        assert_eq!(ci_fix_gate(12, "abc", Some("def"), Some((12, "failed"))), CiFixGate::HeadMoved);
        assert_eq!(ci_fix_gate(12, "abc", Some("def"), None), CiFixGate::HeadMoved);
    }

    #[test]
    fn ci_fix_unreadable_mr_head_uses_latest() {
        assert_eq!(ci_fix_gate(12, "abc", None, Some((12, "failed"))), CiFixGate::Open);
        assert_eq!(ci_fix_gate(12, "abc", Some(""), Some((12, "failed"))), CiFixGate::Open);
        assert_eq!(ci_fix_gate(12, "abc", None, Some((13, "running"))), CiFixGate::PipelineMoved);
    }

    fn ci_job(id: u64, name: &str, reason: &str) -> FailedJob {
        FailedJob { id, name: name.into(), failure_reason: reason.into(), ..Default::default() }
    }

    #[test]
    fn stored_ci_fix_stale_traces_current_infra_skips_claude() {
        // Saklı izler üç stuck job; güncel listede tek düşen job runner_interrupted.
        let current = vec![ci_job(10734, "backend-integration: [rest]", "runner_interrupted")];
        assert_eq!(stored_ci_fix(1637, "c037630c", Some("c037630c"), Some((1637, "failed")), Some(&current), &[], true), StoredCiFix::AllInfra);
        // Sebebi boş job logunda runner satırı varsa yine altyapı.
        let blank = vec![ci_job(5, "crlf-check", "")];
        let traces = vec![(5, "ERROR: Job failed (system failure): pod gone".to_string())];
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "failed")), Some(&blank), &traces, true), StoredCiFix::AllInfra);
    }

    #[test]
    fn stored_ci_fix_current_green_or_moved_skips_claude() {
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "success")), None, &[], true), StoredCiFix::Moved(CiFixGate::PipelineMoved));
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "running")), None, &[], true), StoredCiFix::Moved(CiFixGate::PipelineMoved));
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((13, "failed")), None, &[], true), StoredCiFix::Moved(CiFixGate::PipelineMoved));
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "canceled")), None, &[], true), StoredCiFix::Moved(CiFixGate::PipelineMoved));
        assert_eq!(stored_ci_fix(12, "abc", Some("def"), Some((12, "failed")), None, &[], true), StoredCiFix::Moved(CiFixGate::HeadMoved));
        // Yalnız allow_failure job düşük: izleyici yeşil sayar.
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "failed")), Some(&[]), &[], true), StoredCiFix::NoBlocking);
    }

    #[test]
    fn stored_ci_fix_infra_setting_off_refreshes() {
        // Ayar kapalıyken izleyici altyapıyı ayrıca ele almaz: AllInfra yerine tur güncel izlerle açılır.
        let current = vec![ci_job(10734, "backend-integration: [rest]", "runner_interrupted")];
        assert_eq!(stored_ci_fix(1637, "c037630c", Some("c037630c"), Some((1637, "failed")), Some(&current), &[], false), StoredCiFix::Refresh);
        assert_eq!(stored_ci_fix(1637, "c037630c", Some("c037630c"), Some((1637, "failed")), Some(&current), &[], true), StoredCiFix::AllInfra);
        // Diğer kararlar ayardan etkilenmez.
        assert_eq!(stored_ci_fix(12, "abc", Some("def"), Some((12, "failed")), None, &[], false), StoredCiFix::Moved(CiFixGate::HeadMoved));
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "failed")), Some(&[]), &[], false), StoredCiFix::NoBlocking);
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), None, None, &[], false), StoredCiFix::Keep);
    }

    #[test]
    fn ci_round_refund_never_below_zero() {
        assert_eq!(ci_round_refund(2), 1);
        assert_eq!(ci_round_refund(1), 0);
        assert_eq!(ci_round_refund(0), 0);
    }

    #[test]
    fn ci_read_single_transient_error_rewatches() {
        assert_eq!(ci_read_step(0, CiRead::Transient), (1, CiReadStep::Rewatch));
    }

    #[test]
    fn ci_read_stops_after_consecutive_transient_errors() {
        let mut count = 0;
        for _ in 1..CI_READ_FAILURE_LIMIT {
            let (next, step) = ci_read_step(count, CiRead::Transient);
            assert_eq!(step, CiReadStep::Rewatch);
            count = next;
        }
        assert_eq!(count, CI_READ_FAILURE_LIMIT - 1);
        // Durunca sayaç sıfırlanır: kullanıcı "devam et" dediğinde yeniden N hak vardır.
        assert_eq!(ci_read_step(count, CiRead::Transient), (0, CiReadStep::Stop));
        let message = ci_read_limit_message(CI_READ_FAILURE_LIMIT, "GitLab HTTP 503 Service Unavailable");
        assert!(message.contains("üst üste 3 kez") && message.contains("HTTP 503"));
    }

    #[test]
    fn ci_read_success_resets_counter() {
        let (count, _) = ci_read_step(0, CiRead::Transient);
        let (count, _) = ci_read_step(count, CiRead::Transient);
        assert_eq!(ci_read_step(count, CiRead::Ok), (0, CiReadStep::Proceed));
        assert_eq!(ci_read_step(0, CiRead::Transient), (1, CiReadStep::Rewatch));
    }

    #[test]
    fn ci_read_permission_errors_are_not_transient() {
        assert_eq!(ci_read_kind(&format!("GitLab HTTP 403 Forbidden (/pipelines/12/jobs): {}", "\"403 Forbidden\"")), CiRead::Fatal);
        assert_eq!(ci_read_kind("Job logu alınamadı: HTTP 401 Unauthorized"), CiRead::Fatal);
        assert_eq!(ci_read_kind("Job logu alınamadı: HTTP 404 Not Found"), CiRead::Fatal);
        assert_eq!(ci_read_step(1, CiRead::Fatal), (0, CiReadStep::Stop));
        assert_eq!(ci_read_kind("Pipeline #12: GitLab HTTP 502 Bad Gateway (/pipelines/12/jobs): null"), CiRead::Transient);
        assert_eq!(ci_read_kind("Job logu alınamadı: HTTP 429 Too Many Requests"), CiRead::Transient);
        assert_eq!(ci_read_kind("error sending request: operation timed out"), CiRead::Transient);
        assert_eq!(ci_read_kind("Pipeline #12 için güncel pipeline durumu okunamadı"), CiRead::Transient);
    }

    #[test]
    fn transport_errors_are_transient_reads() {
        // 200 yanıtın gövdesi çözülemedi; durum kodu yok, okuma geçicidir.
        assert_eq!(ci_read_kind("error decoding response body"), CiRead::Transient);
        assert_eq!(ci_read_kind(&format!("Pipeline #12 job listesi okunamadı: {}: error decoding response body: EOF while parsing", TRANSIENT_READ_MARK)), CiRead::Transient);
        // İşaret, gövdedeki rastgele "HTTP 404" metninden önce gelir.
        assert_eq!(ci_read_kind(&format!("{}: error decoding response body: HTTP 404 at line 1", TRANSIENT_READ_MARK)), CiRead::Transient);
        for flags in [(true, false, false, false, false), (false, true, false, false, false), (false, false, true, false, false),
            (false, false, false, true, false), (false, false, false, false, true)] {
            assert!(transport_error_is_transient(flags.0, flags.1, flags.2, flags.3, flags.4), "{:?}", flags);
        }
        assert!(!transport_error_is_transient(false, false, false, false, false));
    }

    #[test]
    fn stored_ci_fix_current_code_failure_refreshes() {
        let current = vec![ci_job(10734, "backend-unit", "script_failure")];
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "failed")), Some(&current), &[], true), StoredCiFix::Refresh);
        // Biri bile kod hatasıysa altyapı sayılmaz.
        let mixed = vec![ci_job(1, "a", "runner_interrupted"), ci_job(2, "b", "script_failure")];
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "failed")), Some(&mixed), &[], true), StoredCiFix::Refresh);
        // Sebebi boş ve logu runner satırı içermeyen job kod hatası sayılır.
        let blank = vec![ci_job(5, "crlf-check", "")];
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "failed")), Some(&blank), &[], true), StoredCiFix::Refresh);
    }

    #[test]
    fn stored_ci_fix_unreadable_keeps_todays_behavior() {
        assert_eq!(stored_ci_fix(12, "abc", None, None, None, &[], true), StoredCiFix::Keep);
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), None, None, &[], true), StoredCiFix::Keep);
        // Pipeline okundu ama job listesi okunamadı.
        assert_eq!(stored_ci_fix(12, "abc", Some("abc"), Some((12, "failed")), None, &[], true), StoredCiFix::Keep);
    }

    #[test]
    fn resume_ci_round_flag_wins() {
        let logs = vec!["Pipeline #12 düştü: a".to_string()];
        assert!(resume_is_ci_round(Some(true), &[], 12));
        assert!(!resume_is_ci_round(Some(false), &logs, 12));
    }

    #[test]
    fn resume_ci_round_legacy_logs() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Düşüş satırından sonra yalnız Claude ve ortam onarımı satırları.
        let cap886 = l(&["Push edildi: c037630c", "Pipeline #1637 düştü: rule-evidence-check, crlf-check", "Araç: Agent", "Rapor alındı: 0 dosya",
            "Ortam onarılınca yarıda kalan turun istemi yeniden verilecek.", "Ön kontrol: Ortam hazır."]);
        assert!(resume_is_ci_round(None, &cap886, 1637));
        assert!(!resume_is_ci_round(None, &cap886, 1638));
        // Tur açılmadı ya da bitti; sonra başka tur (kullanıcı talimatı, eksiksizlik) yarıda kaldı.
        assert!(!resume_is_ci_round(None, &l(&["Pipeline #12 düştü: a", "Pipeline #12 artık düzeltilecek düşüş değil"]), 12));
        assert!(!resume_is_ci_round(None, &l(&["Pipeline #12 düştü: a", "Rapor alındı", "Kullanıcı talimatı: x"]), 12));
        assert!(!resume_is_ci_round(None, &l(&["Pipeline #12 düştü: a", "Rapor alındı", "Rapor kabul edilmedi: y"]), 12));
        assert!(!resume_is_ci_round(None, &l(&["Pipeline #12 düştü: a", "Stage edildi: 1 dosya"]), 12));
        assert!(!resume_is_ci_round(None, &l(&["Kontrol sonucu: ok"]), 12));
    }

    #[test]
    fn rewatch_is_not_counted_by_loop_guard() {
        use crate::model::Phase;
        assert!(loop_guard_counts(Phase::WatchCi, false, false));
        assert!(!loop_guard_counts(Phase::WatchCi, false, true));
        assert!(loop_guard_counts(Phase::Code, false, true));
        assert!(!loop_guard_counts(Phase::Code, true, false));
        assert!(!loop_guard_counts(Phase::Push, false, false));
        // #12, #13, #14, #15 aynı commit için yeniden koşunca izlemeye dönüşler bekçiyi doldurmaz.
        let mut guard = LoopGuard::default();
        let mut visits = guard.visit(Phase::WatchCi, Some("t1"), "h1");
        for _ in 0..6 {
            if loop_guard_counts(Phase::WatchCi, false, true) { visits = guard.visit(Phase::WatchCi, Some("t1"), "h1"); }
        }
        assert!(visits < LOOP_LIMIT);
    }

    #[test]
    fn plain_permission_denial_is_not_sticky() {
        assert_eq!(classify_retry_response(Some(401), "401 Unauthorized"), RetryResponse::NoPermission);
        assert!(!permission_denial_is_sticky(r#"{"message":"401 Unauthorized"}"#));
        assert!(!permission_denial_is_sticky(r#"{"message":"403 Forbidden"}"#));
        assert!(!permission_denial_is_sticky(""));
        assert!(permission_denial_is_sticky(r#"{"error":"insufficient_scope"}"#));
        assert!(permission_denial_is_sticky(r#"{"error":"insufficient_granular_scope"}"#));
    }

    #[test]
    fn pipeline_no_permission_message_keeps_gitlab_detail() {
        let forbidden = pipeline_no_permission_message(403, r#"{"error":"insufficient_scope"}"#, "https://gl/p/1");
        assert!(forbidden.contains("yetkisi yok") && forbidden.contains("Pipeline: https://gl/p/1"));
        assert!(forbidden.ends_with(r#" (GitLab yanıtı: 403 {"error":"insufficient_scope"})"#));
        let expired = pipeline_no_permission_message(401, "  401 Unauthorized ", "https://gl/p/1");
        assert_eq!(expired, "GitLab token'ı geçersiz ya da süresi dolmuş (401). Ayarlar'dan token'ı yenileyin, sonra \"Kaldığı yerden devam et\". (GitLab yanıtı: 401 401 Unauthorized)");
        let long = pipeline_no_permission_message(403, &"x".repeat(500), "u");
        assert!(long.ends_with(&format!("403 {})", "x".repeat(200))));
    }

    #[test]
    fn pick_pipeline_matches_sha() {
        let list = vec![json!({"id":9,"sha":"abc","status":"failed","web_url":"w9"}), json!({"id":11,"sha":"abc","status":"running","web_url":"w11"}), json!({"id":12,"sha":"def","status":"success","web_url":"w12"})];
        let picked = pick_pipeline(&list, "abc").unwrap();
        assert_eq!(picked.id, 11);
        assert!(pick_pipeline(&list, "zzz").is_none());
    }

    #[test]
    fn strip_ansi_and_tail() {
        assert_eq!(strip_ansi("\x1b[31mhata\x1b[0m\r\n"), "hata\n");
        assert_eq!(tail_chars("abcdef", 3), "def");
        assert_eq!(tail_chars("ab", 3), "ab");
    }

    #[test]
    fn resume_phase_for_status_maps_every_status() {
        for status in ACTIVE_STATUSES {
            let _ = resume_phase_for_status(status);
        }
        assert_eq!(resume_phase_for_status("watching_ci"), Phase::WatchCi);
        assert_eq!(resume_phase_for_status("coding"), Phase::Code);
        assert_eq!(resume_phase_for_status("pushing"), Phase::Push);
        for phase in [Phase::Prepare, Phase::Code, Phase::LocalChecks, Phase::Review, Phase::Stage, Phase::Commit, Phase::SyncBase, Phase::Push, Phase::CreateMr, Phase::WatchCi, Phase::Done] {
            assert_eq!(Phase::parse(phase.as_str()), Some(phase));
        }
    }

    #[test]
    fn old_state_json_deserializes() {
        let raw = r#"{"initialized":true,"known_ids":["ABC-1"],"jobs":[{"id":"j","issue_id":"ABC-572","title":"t","branch":"fix/ABC-572-x","base_branch":"master","worktree":"/w","status":"needs_attention","message":"m","logs":["a"],"mr_url":null,"mr_iid":null,"ci_status":null,"session_id":"s","created_at":"c","updated_at":"u"}]}"#;
        let state: Persisted = serde_json::from_str(raw).unwrap();
        assert_eq!(state.jobs[0].fix_round, 0);
        assert!(state.jobs[0].report.is_none());
        let old_config = r#"{"youtrack_url":"https://yt","repo_path":"/r"}"#;
        let config = crate::model::migrate_v1_to_v2(serde_json::from_str(old_config).unwrap());
        assert!(config.host.reviewers.is_empty());
        assert_eq!(config.flow.max_fix_rounds, 3);
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("Dockerfile*", "Dockerfile.ci"));
        assert!(!glob_match("Dockerfile*", "backend/Dockerfile.ci"));
        assert!(glob_match("**/Dockerfile*", "backend/Dockerfile.ci"));
        assert!(glob_match("docker-compose*.yml", "docker-compose.prod.yml"));
        assert!(!glob_match("docker-compose*.yml", "docker-compose.prod.yaml"));
    }

    #[test]
    fn merged_issue_is_marked_done_only_from_review_states() {
        let merged = |state: &str| Issue { state: state.into(), mr_state: Some("merged".into()), mr_primary: true, ..issue() };
        assert!(should_mark_done(&merged("In Review"), "ABC", "Done", false, false));
        assert!(should_mark_done(&merged("Testing"), "ABC", "Done", false, false));
        assert!(!should_mark_done(&merged("Done"), "ABC", "Done", false, false));
        assert!(!should_mark_done(&merged("Open"), "ABC", "Done", false, false), "yeniden açılan iş kapatılmaz");
        assert!(!should_mark_done(&merged("In Progress"), "ABC", "Done", false, false));
        assert!(should_mark_done(&merged("In Progress"), "ABC", "Done", false, true), "Slipway bitirdi, pipeline koşmadan birleşti");
        assert!(!should_mark_done(&merged("Open"), "ABC", "Done", false, true), "yeniden açılan iş Slipway bitirmiş olsa da kapatılmaz");
        assert!(!should_mark_done(&merged("In Review"), "ABC", "", false, false), "boş ayar kapatır");
        assert!(!should_mark_done(&merged("In Review"), "ABC", "Done", true, false), "süren Slipway işi");
        assert!(!should_mark_done(&merged("In Review"), "CW", "Done", false, false));
        assert!(!should_mark_done(&Issue { mr_primary: false, ..merged("In Review") }, "ABC", "Done", false, false), "yalnız anılan iş");
        assert!(!should_mark_done(&Issue { mr_state: Some("opened".into()), ..merged("In Review") }, "ABC", "Done", false, false));
    }

    #[test]
    fn keep_open_issue_is_reopened_once_instead_of_done() {
        let merged = |state: &str| Issue { state: state.into(), mr_state: Some("merged".into()), mr_primary: true, mr_iid: Some(364), ..issue() };
        let act = |i: &Issue, keep: bool, count: u32, finished: bool, secs: u64| merged_action(i, "ABC", "Done", "Open", keep, count, false, finished, secs);
        // Açık tutulmayan iş: eskisi gibi kapanır.
        assert_eq!(act(&merged("In Review"), false, 0, false, 0), MergedAction::Done);
        assert_eq!(act(&merged("Testing"), false, 0, false, 0), MergedAction::Done);
        assert_eq!(act(&merged("Open"), false, 0, false, 0), MergedAction::None);
        // Açık tutulan iş: Done yok; CI Testing'e çekince hemen geri açılır.
        assert_eq!(act(&merged("Testing"), true, 0, false, 0), MergedAction::Reopen);
        assert_eq!(act(&merged("In Review"), true, 0, false, 0), MergedAction::None, "CI'ın Testing geçişi beklenir");
        assert_eq!(act(&merged("In Review"), true, 0, false, KEEP_OPEN_GRACE_SECS), MergedAction::Reopen, "CI geçirmezse bekleme sonunda");
        assert_eq!(act(&merged("In Progress"), true, 0, true, KEEP_OPEN_GRACE_SECS), MergedAction::Reopen);
        assert_eq!(act(&merged("In Progress"), true, 0, false, KEEP_OPEN_GRACE_SECS), MergedAction::None);
        // Zaten açık: hiçbir şey yazılmaz; ilk görülüşte yalnız kayıt.
        assert_eq!(act(&merged("Open"), true, 0, false, 0), MergedAction::Record);
        assert_eq!(act(&merged("Open"), true, 1, false, 0), MergedAction::None);
        // Kapanmış (Done) iş geri açılmaz.
        assert_eq!(act(&merged("Done"), true, 0, false, KEEP_OPEN_GRACE_SECS), MergedAction::None);
        assert_eq!(act(&merged("Done"), true, 1, false, 0), MergedAction::None);
        assert_eq!(merged_action(&merged("Testing"), "ABC", "Done", "Open", true, 0, true, false, 0), MergedAction::None, "süren Slipway işi");
        assert_eq!(merged_action(&merged("Testing"), "ABC", "Done", " ", true, 0, false, false, 0), MergedAction::None, "boş ayar");
        assert_eq!(act(&Issue { mr_primary: false, ..merged("Testing") }, true, 0, false, 0), MergedAction::None);
        assert_eq!(act(&Issue { mr_state: Some("opened".into()), ..merged("Testing") }, true, 0, false, 0), MergedAction::None);
        assert!(is_keep_open("ABC-780", &[" abc-780 ".into()]) && !is_keep_open("ABC-78", &["ABC-780".into()]));
        assert_eq!(reopen_key("ABC-780", 364), "ABC-780!364");
    }

    #[test]
    fn keep_open_reopen_is_reasserted_within_window_up_to_cap() {
        let merged = |state: &str| Issue { state: state.into(), mr_state: Some("merged".into()), mr_primary: true, mr_iid: Some(364), ..issue() };
        let act = |state: &str, count: u32, secs: u64| merged_action(&merged(state), "ABC", "Done", "Open", true, count, false, true, secs);
        // 20 dakikada açıldı, master pipeline'ı sonra Testing'e çekti: pencere içinde yeniden açılır.
        assert_eq!(act("Testing", 1, KEEP_OPEN_GRACE_SECS + 600), MergedAction::Reopen);
        // Testing görülünce açıldı, MR pipeline'ı In Review'a çekti: yeniden açılır, bekleme gerekmez.
        assert_eq!(act("In Review", 1, 60), MergedAction::Reopen);
        assert_eq!(act("In Review", KEEP_OPEN_MAX_REOPENS - 1, 60), MergedAction::Reopen);
        // Hak doldu ya da pencere kapandı: karışılmaz.
        assert_eq!(act("Testing", KEEP_OPEN_MAX_REOPENS, 60), MergedAction::None, "hak doldu");
        assert_eq!(act("Testing", 1, KEEP_OPEN_REASSERT_SECS), MergedAction::None, "pencere kapandı");
        assert_eq!(act("In Review", 1, KEEP_OPEN_REASSERT_SECS + 1), MergedAction::None);
        // Pencere içinde bile kullanıcının In Progress'e alması yeniden açılmaz.
        assert_eq!(act("In Progress", 1, 60), MergedAction::None);
    }

    #[test]
    fn keep_open_issue_is_never_auto_started() {
        let types = vec!["Bug".to_string()];
        let open = Issue { state: "Open".into(), kind: "Bug".into(), description: "Kabul kriterleri:\n- liste filtrelenir".into(), ..issue() };
        assert!(auto_start_block(&open, "ABC", &types, "In Progress", false, true).is_some_and(|b| b.contains("elle")));
        let merged = Issue { mr_url: Some("u".into()), mr_state: Some("merged".into()), ..open.clone() };
        assert!(auto_start_block(&merged, "ABC", &types, "In Progress", false, false).is_some(), "birleşik MR'ı olan iş zaten başlamaz");
    }

    #[test]
    fn old_config_loads_keep_open_defaults() {
        let config = crate::model::migrate_v1_to_v2(serde_json::from_str(r#"{"youtrack_done_state":"Done"}"#).unwrap());
        assert!(config.tracker.keep_open_issues.is_empty());
        assert_eq!(config.tracker.states.reopen, "Open");
        let saved: crate::model::Persisted = serde_json::from_str(r#"{"initialized":true,"known_ids":[],"jobs":[]}"#).unwrap();
        assert!(saved.reopened_mrs.is_empty());
        let counts: crate::model::Persisted = serde_json::from_str(r#"{"initialized":true,"known_ids":[],"jobs":[],"reopened_mrs":{"ABC-780!364":2}}"#).unwrap();
        assert_eq!(counts.reopened_mrs.get("ABC-780!364"), Some(&2));
        let keys: crate::model::Persisted = serde_json::from_str(r#"{"initialized":true,"known_ids":[],"jobs":[],"reopened_mrs":["ABC-780!364"]}"#).unwrap();
        assert_eq!(keys.reopened_mrs.get("ABC-780!364"), Some(&1));
    }

    #[test]
    fn open_mr_with_conflict_is_detected() {
        use serde_json::json;
        assert!(mr_conflicts(&json!({"state": "opened", "detailed_merge_status": "conflict", "has_conflicts": true})));
        assert!(mr_conflicts(&json!({"state": "opened", "detailed_merge_status": "checking", "has_conflicts": true})));
        assert!(!mr_conflicts(&json!({"state": "opened", "detailed_merge_status": "mergeable", "has_conflicts": false})));
        assert!(!mr_conflicts(&json!({"state": "opened", "detailed_merge_status": "checking"})), "hesaplanıyor: karar yok");
        assert!(!mr_conflicts(&json!({"state": "merged", "detailed_merge_status": "conflict", "has_conflicts": true})));
        assert!(mr_conflicts_at_head(&json!({"state": "opened", "sha": "e674", "detailed_merge_status": "conflict"}), "e674"));
        assert!(!mr_conflicts_at_head(&json!({"state": "opened", "sha": "ed41", "detailed_merge_status": "conflict", "has_conflicts": true}), "e674"), "eski baş");
        assert!(!mr_conflicts_at_head(&json!({"state": "opened", "sha": "e674", "detailed_merge_status": "checking", "has_conflicts": true}), "e674"), "hesaplanıyor");
    }

    #[test]
    fn next_decision_number_skips_numbers_taken_on_any_branch() {
        let paths = "docs/decisions/D-011-example.md\ndocs/decisions/D-012-example.md\n\ndocs/decisions/README.md\ndocs/decisions/D-9-kisa.md\n";
        assert_eq!(next_decision_number(paths), Some(13));
        assert_eq!(next_decision_number("docs/decisions/README.md\n"), None);
        assert_eq!(next_decision_number(""), None);
    }

    #[test]
    fn decision_clash_finds_own_records_taken_elsewhere() {
        let names: Vec<String> = ["D-020-example.md", "D-021-cache.md", "D-021-retry.md", "README.md", "D-x.md"].iter().map(|s| s.to_string()).collect();
        let base = "docs/decisions/D-020-example.md\ndocs/decisions/D-021-retry.md\n";
        let own = own_decisions(&names, base);
        assert_eq!(own, vec!["docs/decisions/D-021-cache.md"]);
        let taken = "docs/decisions/D-021-retry.md\ndocs/decisions/D-022-queue.md\ndocs/decisions/README.md\n";
        assert_eq!(decision_clashes(&own, taken), own);
        assert_eq!(next_decision_number(taken), Some(23));
        // Kendi kaydı başka dalda (ör. master'ı birleştirmiş bir dalda) aynı adla durursa çakışma değildir.
        assert!(decision_clashes(&own, "docs/decisions/D-021-cache.md\ndocs/decisions/D-020-example.md\n").is_empty());
        assert!(decision_clashes(&own, "docs/decisions/D-019-a.md\n").is_empty());
        assert_eq!(decision_number("docs/decisions/D-007-a.md"), Some(7));
    }

    #[test]
    fn migration_number_reads_leading_digits() {
        assert_eq!(migration_number("backend/alembic/versions/109_cart_session_marks.py"), Some(109));
        assert_eq!(migration_number("backend/alembic/versions/__init__.py"), None);
        assert_eq!(migration_number("backend/alembic/versions/README"), None);
    }

    #[test]
    fn next_migration_number_uses_every_branch() {
        let paths = "backend/alembic/versions/107_add_order_index.py\nbackend/alembic/versions/108_add_sku_column.py\n\nbackend/alembic/env.py\ndocs/decisions/D-200-x.md\n";
        assert_eq!(next_migration_number(paths), Some(109));
        assert_eq!(next_migration_number(""), None);
    }

    #[test]
    fn migration_review_notes_free_number_and_stops_on_clash() {
        let job = vec!["backend/alembic/versions/109_cart_session_marks.py".to_string()];
        let note = migration_review(&job, "backend/alembic/versions/108_add_sku_column.py\n").unwrap();
        assert!(note.contains("109_cart_session_marks.py") && note.contains("teyit"));
        let err = migration_review(&job, "backend/alembic/versions/108_a.py\nbackend/alembic/versions/109_baska_is.py\n").unwrap_err();
        assert!(err.contains("109_cart_session_marks.py") && err.contains("sıradaki boş numara 110"));
        let two = vec![job[0].clone(), "backend/alembic/versions/111_x.py".to_string()];
        assert_eq!(migration_clashes(&two, "backend/alembic/versions/109_baska_is.py\n"), vec![job[0].clone()]);
        assert!(migration_clashes(&two, "backend/alembic/versions/108_a.py\n").is_empty());
    }

    #[test]
    fn rework_base_note_lists_conflicts() {
        assert!(rework_base_note("master", &[], "Slipway").contains("origin/master dala alındı; çakışma yok"));
        let note = rework_base_note("master", &["backend/tests/unit/checkout/test_payment_retry.py".into()], "Slipway");
        assert!(note.contains("çakışma işaretleri") && note.contains("test_payment_retry.py"));
    }

    #[test]
    fn pipeline_wait_counts_running_time_not_queue() {
        let limit = Duration::from_secs(90 * 60);
        let min = |m: u64| Duration::from_secs(m * 60);
        assert!(!pipeline_wait_exceeded(None, min(100), limit));            // kuyrukta 100 dk: sürer
        assert!(!pipeline_wait_exceeded(Some(min(31)), min(120), limit));   // Yeniden koşuda sınır baştan
        assert!(pipeline_wait_exceeded(Some(min(91)), min(91), limit));
        assert!(pipeline_wait_exceeded(None, min(271), limit));             // toplam üst sınır
    }

    #[test]
    fn merged_mr_closes_only_waiting_jobs() {
        assert!(closes_on_merge("awaiting_approval") && closes_on_merge("needs_attention") && closes_on_merge("stopped"));
        assert_eq!(user_instructions(&["x".into(), "Kullanıcı talimatı: benchmark kapsam dışı".into()]), vec!["benchmark kapsam dışı".to_string()]);
        assert!(!closes_on_merge("coding") && !closes_on_merge("watching_ci") && !closes_on_merge("done"));
    }

    #[test]
    fn bench_runs_only_for_backend_or_benchmark_changes() {
        assert!(bench_needed(&["backend/app/modules/payments/pipeline/gates.py".into()]));
        assert!(bench_needed(&["frontend/src/x.tsx".into(), "backend/e2e/scenarios/a.yaml".into()]));
        assert!(!bench_needed(&["frontend/src/x.tsx".into(), "docs/decisions/D-1.md".into(), "backend/tests/unit/a.py".into()]));
        assert_eq!(bench_verdict(0), BenchVerdict::Pass);
        assert_eq!(bench_verdict(1), BenchVerdict::Regression);
        assert_eq!(bench_verdict(2), BenchVerdict::Infra);
        assert_eq!(bench_verdict(3), BenchVerdict::Infra);
        assert!(phase_needs_slot(Phase::Bench));
        assert_eq!(resume_phase_for_status("benchmarking"), Phase::Bench);
        assert_eq!(bench_base_label_legacy("ABC-1", "0123456789abcdef", "fedcba9876"), "ABC-1-p1-once-0123456789ab-fedcba98");
        let claude = bench_base_label("ABC-1", "0123456789abcdef", "fedcba9876", "claude:claude-sonnet-5");
        assert!(claude.starts_with("ABC-1-p1-once-0123456789ab-fedcba98-m") && claude.len() == "ABC-1-p1-once-0123456789ab-fedcba98-m".len() + 6, "{}", claude);
        assert_ne!(claude, bench_base_label("ABC-1", "0123456789abcdef", "fedcba9876", "openai:gpt-5.4-mini"), "model değişince taban geçersiz");
        assert_eq!(claude, bench_base_label("ABC-1", "0123456789abcdef", "fedcba9876", "claude:claude-sonnet-5"));
        let r = BenchResult { pack: "smoke".into(), base_sha: "0123456789".into(), rc: 1, summary: "vaka x: DOĞRU → YANLIŞ".into(), ..Default::default() };
        assert!(bench_comment(&r, "https://mr/1", "Slipway").contains("GERİLEME VAR") && bench_mr_lines(&r).contains("vaka x"));
    }

    #[test]
    fn advice_is_normalized_to_safe_options() {
        let v = json!({"summary": "s", "options": [
            {"label": "A", "action": "rework", "instruction": "yap", "recommended": true},
            {"label": "B", "action": "sil", "instruction": "x", "recommended": true},
            {"label": "C", "action": "rework", "instruction": ""},
            {"label": "D", "action": "retry"}, {"label": "E", "action": "close"}, {"label": "F", "action": "close"}]});
        let a = normalize_advice(&v, "m", "t").unwrap();
        assert_eq!(a.options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(), vec!["A", "B", "D", "E"]);
        assert_eq!(a.options[1].action, "rework");
        assert_eq!(a.options.iter().filter(|o| o.recommended).count(), 1);
        assert!(a.options[0].recommended && a.for_message == "m");
        assert!(normalize_advice(&json!({"options": []}), "m", "t").is_none());
        let none = normalize_advice(&json!({"options": [{"label": "X", "action": "retry"}]}), "m", "t").unwrap();
        assert!(none.options[0].recommended);
    }

    #[test]
    fn only_idle_jobs_can_be_closed() {
        assert!(can_close("awaiting_approval") && can_close("needs_attention") && can_close("done") && can_close("stopped"));
        for status in ACTIVE_STATUSES { assert!(!can_close(status), "{status}"); }
        assert!(!can_close("closed") && !closes_on_merge("closed"));
    }

    #[test]
    fn only_heavy_phases_wait_for_the_slot() {
        for phase in [Phase::Prepare, Phase::Code, Phase::LocalChecks, Phase::Review] { assert!(phase_needs_slot(phase)); }
        for phase in [Phase::Stage, Phase::Commit, Phase::SyncBase, Phase::Push, Phase::CreateMr, Phase::WatchCi] { assert!(!phase_needs_slot(phase)); }
    }

    #[test]
    fn detailed_report_shows_step_logs_wider_for_failures() {
        let step = |name: &str, ok: bool| CheckStep { name: name.into(), ok, duration_s: 3.0, summary: "özet".into(), log_path: format!("/x/{}.log", name), ..Default::default() };
        let summary = CheckSummary { steps: vec![step("frontend-tsc", true), step("frontend-test", false), step("lint", true)], ..Default::default() };
        let report = detailed_check_report(&summary, "# Başlık", |path| match path {
            "/x/frontend-tsc.log" => Some("a".repeat(2000)),
            "/x/frontend-test.log" => Some(format!("{}SON", "b".repeat(5000))),
            _ => None,
        });
        assert!(report.starts_with("# Başlık"));
        assert!(report.contains("━━ HATA frontend-test") && report.contains(&format!("{}SON", "b".repeat(5000))));
        assert!(report.contains("━━ ok   frontend-tsc") && report.contains("… (logun sonu)") && !report.contains(&"a".repeat(801)));
        assert!(report.contains("━━ ok   lint") && report.contains("(log yok)"));
    }

    #[test]
    fn title_is_shortened_at_clause_boundary() {
        // Kelime sınırı "..., kargo" bırakıyordu.
        let s = "Sepet tutarı B-5: kampanya hesaplayıcısında ürün–kupon eşleştirmesi, kargo payı, iade havuzunun daraltılması; stok uyarısı dayanakları";
        assert_eq!(shorten_title(s, 70), "Sepet tutarı B-5: kampanya hesaplayıcısında ürün–kupon eşleştirmesi");
        // "..., Kuyruk" yerine son tam yan cümle.
        let s = "Kuyruk/DB dayanıklılık: toplu e-posta işleri kuyruğu tıkıyor, Kuyruk oturumları dakikalarca açık işlem tutuyor";
        assert_eq!(shorten_title(s, 70), "Kuyruk/DB dayanıklılık: toplu e-posta işleri kuyruğu tıkıyor");
        // sığan başlık olduğu gibi kalır, sondaki noktalama atılır
        assert_eq!(shorten_title("Sepet düzeltmeleri.", 70), "Sepet düzeltmeleri");
        // yan cümle sınırı çok erken: kelime sınırı, sondaki bağlaç atılır
        let s = "Ödeme: İptal'e basınca kart provizyonu ve kargo kaydı ile yarım sipariş tutarı iade edilsin";
        let cut = shorten_title(s, 60);
        assert!(cut.chars().count() <= 60 && !cut.ends_with(" ile") && !cut.ends_with(" ve"), "{}", cut);
        assert!(s.starts_with(&cut));
        // ondalık virgül sınır değildir
        assert_eq!(shorten_title("Oran 12,5 olur ve sepet motoru toplamı yeniden hesaplar, kupon indirimi düşer", 50).contains("12,5"), true);
        let issue = Issue { summary: "Sepet tutarı B-5: kampanya hesaplayıcısında ürün–kupon eşleştirmesi, kargo payı, iade havuzunun daraltılması".into(), ..issue() };
        let title = fallback_commit_title(&issue, "payments");
        assert_eq!(title, "fix(payments): Sepet tutarı B-5: kampanya hesaplayıcısında ürün–kupon eşleştirmesi (ABC-572)");
        assert!(commit_title_valid(&title, "ABC-572"));
    }

    #[test]
    fn remote_branch_is_adopted_by_relation() {
        assert_eq!(remote_branch_action(true, false, false), RemoteAction::Nothing);
        assert_eq!(remote_branch_action(true, true, true), RemoteAction::Nothing);
        assert_eq!(remote_branch_action(false, true, true), RemoteAction::FastForward);
        assert_eq!(remote_branch_action(false, false, true), RemoteAction::Merge);
        assert_eq!(remote_branch_action(false, true, false), RemoteAction::StopDirty);
        assert_eq!(remote_branch_action(false, false, false), RemoteAction::StopDirty);
    }

    #[test]
    fn watch_follows_mr_head_not_stale_local_pipeline() {
        // Taban dal elle dala birleştirildi; MR başı yeni commit, yerel eski.
        assert_eq!(watch_target_sha("aaa", Some("bbb"), false), "bbb");
        // push'tan hemen sonra GitLab eski başı gösterir (yerelin atası): yerel izlenir
        assert_eq!(watch_target_sha("aaa", Some("old"), true), "aaa");
        assert_eq!(watch_target_sha("aaa", None, false), "aaa");
        assert_eq!(watch_target_sha("aaa", Some(""), false), "aaa");
        assert!(pipeline_is_current("bbb", Some("bbb")));
        assert!(!pipeline_is_current("aaa", Some("bbb")));
        assert!(pipeline_is_current("aaa", None));
    }

    #[test]
    fn ci_failed_tests_are_parsed_and_compared_with_base() {
        let trace = "\x1b[31mFAILED tests/unit/test_a.py::test_one - AssertionError: x\x1b[0m\nFAILED tests/unit/test_a.py::TestX::test_two\nERROR tests/integration/test_b.py::test_three - Timeout\n= 3 failed, 10 passed =\n FAIL  src/features/x/__tests__/a.test.tsx > grup > ad\nFAILED tests/unit/test_a.py::test_one - tekrar";
        let tests = ci_failed_tests(&trace.replace("\\x1b", "\x1b"));
        assert_eq!(tests, vec!["tests/unit/test_a.py::test_one", "tests/unit/test_a.py::TestX::test_two", "tests/integration/test_b.py::test_three", "src/features/x/__tests__/a.test.tsx > grup > ad"]);
        assert!(ci_failed_tests("ruff check: 2 errors\nFound 2 errors.").is_empty());
        assert!(same_test("backend/tests/unit/test_a.py::test_one", "tests/unit/test_a.py::test_one"));
        assert!(!same_test("tests/unit/test_a.py::test_one", "tests/unit/test_a.py::test_one_more"));
        let ours = vec![("backend-unit".to_string(), vec!["tests/unit/test_a.py::test_one".to_string()])];
        assert!(ci_failures_preexisting(&ours, &["tests/unit/test_a.py::test_one".into(), "tests/x.py::y".into()]));
        assert!(!ci_failures_preexisting(&ours, &["tests/x.py::y".into()]));
        // test adı çıkmayan job (lint) varsa karar verilemez
        let with_lint = vec![ours[0].clone(), ("lint".to_string(), Vec::new())];
        assert!(!ci_failures_preexisting(&with_lint, &["tests/unit/test_a.py::test_one".into()]));
        assert!(!ci_failures_preexisting(&[], &[]));
        let list = vec![json!({"id": 30, "sha": "c", "status": "running"}), json!({"id": 29, "sha": "b", "status": "failed"}), json!({"id": 28, "sha": "a", "status": "success"})];
        assert_eq!(latest_finished_pipeline(&list).map(|p| p.id), Some(29));
        let summary = CheckSummary { failed_tests: vec![FailedTest { file: "tests/unit/test_a.py".into(), name: "test_one".into(), classification: "pre-existing".into(), ..Default::default() },
            FailedTest { file: "tests/unit/test_b.py".into(), name: "test_new".into(), classification: "related".into(), ..Default::default() }], ..Default::default() };
        let ids = preexisting_test_ids(Some(&summary));
        assert!(ids.contains(&"tests/unit/test_a.py::test_one".to_string()) && !ids.iter().any(|i| i.contains("test_new")));
    }

    #[test]
    fn bench_model_progress_and_rerun_rules() {
        assert_eq!(bench_script_model("PROJECT=\"slipway-bench\"\nMODEL=\"claude:claude-sonnet-5\"\nX=1"), Some("claude:claude-sonnet-5".into()));
        assert_eq!(bench_script_model("MODEL=$2"), None);
        assert_eq!(short_hash("claude:claude-sonnet-5"), short_hash(" claude:claude-sonnet-5 "));
        let own = "ABC-2-p1-once-0123456789ab-fedcba98-mabc123";
        assert!(bench_base_shareable("ABC-1-p1-once-0123456789ab-fedcba98-mabc123", own, "-p1-once-0123456789ab-fedcba98-mabc123", "-p1-once-0123456789ab-fedcba98", None, "m"));
        assert!(!bench_base_shareable(own, own, "-p1-once-0123456789ab-fedcba98-mabc123", "-p1-once-0123456789ab-fedcba98", None, "m"));
        // eski adlı klasör yalnız meta.json modeli aynıysa
        assert!(bench_base_shareable("ABC-2-p1-once-0123456789ab-fedcba98", own, "-p1-once-0123456789ab-fedcba98-mabc123", "-p1-once-0123456789ab-fedcba98", Some("claude:claude-sonnet-5"), "claude:claude-sonnet-5"));
        assert!(!bench_base_shareable("ABC-2-p1-once-0123456789ab-fedcba98", own, "-p1-once-0123456789ab-fedcba98-mabc123", "-p1-once-0123456789ab-fedcba98", Some("openai:gpt-5.4-mini"), "claude:claude-sonnet-5"));
        assert!(!bench_base_shareable("ABC-2-p1-once-0123456789ab-fedcba98", own, "-p1-once-0123456789ab-fedcba98-mabc123", "-p1-once-0123456789ab-fedcba98", None, "claude:claude-sonnet-5"));
        assert_eq!(bench_progress_message(&[("taban", 12), ("dal", 8)], Some(29)), "Benchmark: taban 12/29 · dal 8/29");
        assert_eq!(bench_progress_message(&[("dal", 3)], None), "Benchmark: dal 3");
        assert_eq!(count_lines("{}\n{}\n\n"), 2);
        assert_eq!(bench_case_total(&json!({"cases": [1, 2, 3]})), Some(3));
        assert_eq!(bench_case_total(&json!({"totals": {"overall": {"cases": 29}}})), Some(29));
        assert_eq!(bench_case_total(&json!({})), None);
        assert!(!bench_rerun_needed(&["docs/decisions/D-030-x.md".into(), "README.md".into()]));
        assert!(!bench_rerun_needed(&["frontend/src/x.tsx".into(), "backend/tests/unit/test_a.py".into()]));
        assert!(bench_rerun_needed(&["docs/decisions/D-030-x.md".into(), "backend/app/modules/payments/x.py".into()]));
        assert!(bench_rerun_needed(&["backend/requirements.txt".into()]));
        assert!(bench_rerun_needed(&["backend/alembic/versions/110_x.py".into()]));
    }

    #[test]
    fn interrupted_jobs_resume_in_cli_then_list_order() {
        assert!(resumes_on_start("coding") && resumes_on_start("benchmarking") && resumes_on_start("queued"));
        assert!(!resumes_on_start("stopping") && !resumes_on_start("watching_ci"));
        assert!(!resumes_on_start("awaiting_approval") && !resumes_on_start("needs_attention") && !resumes_on_start("done"));
        let cli = vec!["ABC-732".to_string(), "ABC-719".to_string()];
        let auto = vec!["ABC-719".to_string(), "ABC-731".to_string(), "ABC-732".to_string()];
        assert_eq!(start_order(&cli, &auto), vec!["ABC-732", "ABC-719", "ABC-731"]);
        assert_eq!(start_order(&[], &auto), auto);
    }

    #[test]
    fn infra_steps_do_not_open_fix_round() {
        let step = |name: &str, summary: &str, infra: bool| CheckStep { name: name.into(), ok: false, summary: summary.into(), infra, ..Default::default() };
        for s in [step("compose-up", "minio unhealthy", false), step("role-setup", "", false), step("backend-unit", "rc=137", false), step("frontend-test", "x", true)] {
            let summary = CheckSummary { ok: false, steps: vec![s.clone()], ..Default::default() };
            match check_outcome(&summary) { CheckOutcome::Infra(m) => assert!(m.contains(&s.name), "{m}"), other => panic!("{}: {:?}", s.name, other) }
        }
        let ok_infra = CheckSummary { ok: true, steps: vec![CheckStep { name: "compose-up".into(), ok: true, ..Default::default() }], ..Default::default() };
        assert_eq!(check_outcome(&ok_infra), CheckOutcome::Pass);
        let code = CheckSummary { ok: false, steps: vec![step("backend-unit", "3 failed", false)], ..Default::default() };
        assert!(matches!(check_outcome(&code), CheckOutcome::Related(_)));
        // Sonuç yeşilse sonucu belirlemeyen adımın altyapı izi (baseline 137, uyarı adımı) geçen koşuyu bozmaz.
        for s in [step("baseline-backend", "rc=137", true), step("baseline-backend", "Killed", false), step("frontend-visual", "x", true), step("isolate-backend", "rc=137", false)] {
            let summary = CheckSummary { ok: true, steps: vec![s.clone()], ..Default::default() };
            assert_eq!(check_outcome(&summary), CheckOutcome::Pass, "{}", s.name);
        }
        // Sonuç kırmızıyken de altyapı izi yalnız sonucu belirleyen adımda sayılır: gerçek test hatası Claude'a gider.
        let mixed = CheckSummary { ok: false, steps: vec![step("baseline-backend", "rc=137", true), step("backend-unit", "3 failed", false)], ..Default::default() };
        assert!(matches!(check_outcome(&mixed), CheckOutcome::Related(_)));
        // OOM ile ölen adımın özeti çoğunlukla yalnız "Killed".
        let oom = CheckSummary { ok: false, steps: vec![step("backend-integration", "Killed", false)], ..Default::default() };
        assert!(matches!(check_outcome(&oom), CheckOutcome::Infra(_)));
        assert!(super::step_was_killed("bash: line 1: 4242 Killed: 9") && !super::step_was_killed("test_job_killed_on_timeout FAILED"));
        assert!(super::is_gating_step("compose-up") && super::is_gating_step("backend-unit") && !super::is_gating_step("files-changed"));
        // Eski özet (infra alanı yok) yüklenir.
        let old: CheckStep = serde_json::from_str(r#"{"name":"compose-up","ok":false,"duration_s":1,"summary":"x","log_path":""}"#).unwrap();
        assert!(!old.infra && !old.timeout);
    }

    #[test]
    fn timed_out_gating_step_goes_to_claude_not_infra() {
        let timed = |name: &str, infra: bool, timeout: bool, summary: &str| CheckStep { name: name.into(), ok: false, infra, timeout, summary: summary.into(), ..Default::default() };
        // Kabuk zaman aşımını `infra` işaretlese de (S1 sürümü) Rust altyapı saymaz; adım Claude'a gider.
        for s in [timed("backend-unit", true, true, "zaman aşımı (süre sınırında öldürüldü)"),
                  timed("backend-integration", true, false, "zaman aşımı (süre sınırında öldürüldü)"),
                  timed("contract-drift", false, true, "rc=137"),
                  timed("frontend-test", true, false, "SLIPWAY_TIMEOUT: 600s sonra öldürüldü")] {
            assert!(super::step_timed_out(&s) && !super::step_is_infra(&s), "{}", s.name);
            let summary = CheckSummary { ok: false, steps: vec![s.clone()], ..Default::default() };
            assert!(matches!(check_outcome(&summary), CheckOutcome::Related(_)), "{}", s.name);
        }
        // compose-up ve role-setup zaman aşımında da altyapıdır; zaman aşımı olmayan 137 ve `infra` işareti de.
        for s in [timed("compose-up", false, true, "zaman aşımı (süre sınırında öldürüldü)"), timed("role-setup", true, true, ""),
                  timed("backend-unit", false, false, "bellek yetmediği için öldürüldü (rc=137)"), timed("backend-unit", true, false, "docker run 125")] {
            assert!(super::step_is_infra(&s), "{}", s.name);
            let summary = CheckSummary { ok: false, steps: vec![s.clone()], ..Default::default() };
            assert!(matches!(check_outcome(&summary), CheckOutcome::Infra(_)), "{}", s.name);
        }
        let parsed: CheckStep = serde_json::from_str(r#"{"name":"backend-unit","ok":false,"summary":"zaman aşımı","infra":true,"timeout":true}"#).unwrap();
        assert!(parsed.timeout && !super::step_is_infra(&parsed));
    }

    #[test]
    fn branded_vars_use_slipway_prefix_and_ignore_blank_values() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        assert_eq!(branded_var("BASH", env(&[("OTHER_BASH", "/o"), ("SLIPWAY_BASH", "/s")])).as_deref(), Some("/s"));
        assert_eq!(branded_var("BASH", env(&[("OTHER_BASH", "/o"), ("SLIPWAY_BASH", " ")])), None);
        assert_eq!(branded_var("BASH", env(&[])), None);
        assert_eq!(branded_env("ISSUE", "ABC-1"), [("SLIPWAY_ISSUE".to_string(), "ABC-1".to_string())]);
    }

    #[test]
    fn script_env_passes_node_and_contract_drift() {
        use super::script_env as f;
        let get = |env: &[(String, String)], key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        let check = f(" /n/bin ", Some(true));
        assert_eq!(get(&check, "SLIPWAY_NODE_BIN").as_deref(), Some("/n/bin"));
        assert_eq!(get(&check, "SLIPWAY_CONTRACT_DRIFT").as_deref(), Some("1"));
        assert_eq!(check.len(), 2);
        assert_eq!(get(&f("", Some(false)), "SLIPWAY_CONTRACT_DRIFT").as_deref(), Some("0"));
        // Ayarda Node klasörü yoksa betik kendi varsayılanını kullanır; ön kontrol contract-drift bilmez.
        assert!(f("  ", None).is_empty());
        assert_eq!(get(&f("/n/bin", None), "SLIPWAY_CONTRACT_DRIFT"), None);
        // Eski config.json (alan yok) contract-drift'i açık yükler.
        let config = crate::model::migrate_v1_to_v2(serde_json::from_str(r#"{"youtrack_url":"https://yt"}"#).unwrap());
        assert!(config.flow.contract_drift_check);
    }

    #[test]
    fn blocked_reason_infra_detection() {
        use super::blocked_reason_is_infra as f;
        assert!(f("Docker daemon'a bağlanılamadı, testler koşamadı"));
        assert!(f("Cannot connect to the Docker daemon at unix:///var/run/docker.sock"));
        assert!(f("pytest exit 137 ile öldü (bellek yetmedi)"));
        assert!(!f("Kabul ölçütü belirsiz: hangi rol yetkili olmalı?"));
        assert!(!f("Staging ortamında doğrulama gerekiyor"));
        // İşin konusu docker-compose ya da konteyner olan gerçek engel altyapı sayılmaz.
        assert!(!f("docker-compose.yml içinde yeni servisin adı ne olmalı belirsiz; container ağı kararını teknik lider vermeli"));
        assert!(!f("Zoom entegrasyonu için hangi oda (room) ayarı kullanılacak belirsiz"));
        assert!(!f("MinIO bucket adı kabul ölçütünde verilmemiş"));
        assert!(!f("Dış ödeme servisine istek connection refused dönüyor, sözleşme belirsiz"));
        assert!(f("Postgres konteyneri ayağa kalkmadı: connection refused localhost:5432"));
        assert!(f("backend-integration OOMKilled oldu"));
        assert!(f("compose up sırasında minio unhealthy kaldı"));
    }

    #[test]
    fn preflight_exit_code_decides() {
        use super::preflight_result as p;
        assert_eq!(p(0, "Docker yanıt veriyor\nOrtam hazır.\n\n", ""), Ok("Ortam hazır.".into()));
        assert_eq!(p(0, "", ""), Ok("ortam hazır".into()));
        let err = p(2, "Docker denetleniyor\nColima başlatılamadı, VM belleği yetersiz.\n", "uyarı").unwrap_err();
        assert!(err.contains("çıkış 2") && err.ends_with("Colima başlatılamadı, VM belleği yetersiz."), "{err}");
        let err = p(1, "  \n", "satır\nbash: preflight.sh: komut bulunamadı").unwrap_err();
        assert!(err.contains("çıkış 1") && err.contains("komut bulunamadı"), "{err}");
        assert_eq!(p(-1, "", &"é".repeat(1000)).unwrap_err().chars().filter(|c| *c == 'é').count(), 300);
    }

    #[test]
    fn usage_limit_is_not_transient_and_retry_time_is_read() {
        use super::{is_transient_claude_error, is_usage_limit_error as u, usage_limit_retry_at as at};
        use chrono::TimeZone;
        let tz = chrono::FixedOffset::east_opt(3 * 3600).unwrap();
        let now = tz.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap();
        let session = "Claude Code hata bildirdi (success): You've hit your session limit · resets 1:10pm (Europe/Istanbul)";
        let weekly = "You've hit your weekly limit · resets 5pm (Europe/Istanbul)";
        assert!(u(session) && u(weekly) && u("Claude AI usage limit reached|1763100000"));
        assert!(!u("API Error: 529 overloaded") && !u("Request timed out") && !u("No conversation found with session ID: x"));
        assert!(!is_transient_claude_error(session));
        assert!(!is_transient_claude_error("You've hit your weekly limit · resets 5pm · rate limit"));
        assert_eq!(at(session, now), tz.with_ymd_and_hms(2026, 11, 13, 13, 11, 0).unwrap());
        assert_eq!(at(weekly, now), tz.with_ymd_and_hms(2026, 11, 13, 17, 1, 0).unwrap());
        // Saat geçtiyse yarın.
        assert_eq!(at("hit your session limit · resets 9am", now), tz.with_ymd_and_hms(2026, 11, 14, 9, 1, 0).unwrap());
        assert_eq!(at("hit your session limit · resets 12am", now), tz.with_ymd_and_hms(2026, 11, 14, 0, 1, 0).unwrap());
        // Saat az önce geçtiyse (13:11'deki denemeye yine "resets 1:10pm") ertesi gün değil, 30 dk sonra.
        let just_after = tz.with_ymd_and_hms(2026, 11, 13, 13, 11, 5).unwrap();
        assert_eq!(at(session, just_after), just_after + chrono::Duration::minutes(30));
        let hour_after = tz.with_ymd_and_hms(2026, 11, 13, 14, 50, 0).unwrap();
        assert_eq!(at(session, hour_after), hour_after + chrono::Duration::minutes(30));
        assert_eq!(at("weekly limit · resets Nov 15, 3pm", now), tz.with_ymd_and_hms(2026, 11, 15, 15, 1, 0).unwrap());
        let december = tz.with_ymd_and_hms(2026, 12, 30, 22, 0, 0).unwrap();
        assert_eq!(at("weekly limit · resets Jan 2 at 10am", december), tz.with_ymd_and_hms(2027, 1, 2, 10, 1, 0).unwrap());
        // 8 günden uzak tarih okunmuş sayılmaz.
        assert_eq!(at("weekly limit · resets Jan 2 at 10am", now), now + chrono::Duration::minutes(30));
        // Okunamıyorsa 30 dk.
        assert_eq!(at("usage limit reached", now), now + chrono::Duration::minutes(30));
        assert_eq!(at("weekly limit · resets 13pm", now), now + chrono::Duration::minutes(30));
        let epoch = now.timestamp() + 3600;
        assert_eq!(at(&format!("Claude AI usage limit reached|{}", epoch), now), now + chrono::Duration::minutes(61));
    }

    #[test]
    fn codex_usage_limit_formats_are_read() {
        use super::{is_transient_claude_error, is_usage_limit_error as u, usage_limit_retry_at as at};
        use chrono::TimeZone;
        let tz = chrono::FixedOffset::east_opt(3 * 3600).unwrap();
        let now = tz.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap();
        let today = "Codex başarısız: You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at 1:59 PM.";
        assert!(u(today) && !is_transient_claude_error(today));
        assert!(u(r#"{"type":"error","code":"usage_limit_reached"}"#));
        for other in ["Codex başarısız: context window limit reached", "Codex başarısız: token limit reached for this turn", "max output tokens limit reached"] {
            assert!(!u(other), "{}", other);
        }
        assert_eq!(at(today, now), tz.with_ymd_and_hms(2026, 11, 19, 14, 0, 0).unwrap());
        // Saat geçtiyse ertesi gün; tarihli biçim (sıra eki ve yıl) okunur.
        assert_eq!(at("You've hit your usage limit. Try again at 9:05 AM.", now), tz.with_ymd_and_hms(2026, 11, 20, 9, 6, 0).unwrap());
        assert_eq!(at("You've hit your usage limit. Try again at Nov 21st, 2026 1:59 PM.", now), tz.with_ymd_and_hms(2026, 11, 21, 14, 0, 0).unwrap());
        assert_eq!(at("usage limit · try again on Nov 22nd 8 AM", now), tz.with_ymd_and_hms(2026, 11, 22, 8, 1, 0).unwrap());
        // Süre biçimi.
        assert_eq!(at("You've hit your usage limit, try again in 2 days 3 hours.", now), now + chrono::Duration::minutes(2 * 1440 + 180 + 1));
        assert_eq!(at("usage limit; try again in 5 hours", now), now + chrono::Duration::minutes(301));
        assert_eq!(at("usage limit; try again in 1 hour and 20 minutes", now), now + chrono::Duration::minutes(81));
        assert_eq!(at("usage limit; try again in 45 mins", now), now + chrono::Duration::minutes(46));
        // Okunamayan ya da 8 günden uzak: 30 dk.
        assert_eq!(at("usage limit; try again in 30 days", now), now + chrono::Duration::minutes(30));
        assert_eq!(at("You've hit your usage limit. Try again later.", now), now + chrono::Duration::minutes(30));
    }

    #[test]
    fn waiting_limit_status_is_handled() {
        use super::{can_close, closes_on_merge, retry_start, usage_limit_due};
        use crate::model::{stop_reason, Phase};
        assert!(!ACTIVE_STATUSES.contains(&WAITING_LIMIT), "açılışta needs_attention'a çevrilmemeli");
        assert!(can_close(WAITING_LIMIT) && closes_on_merge(WAITING_LIMIT));
        assert_eq!(resume_phase_for_status(WAITING_LIMIT), Phase::Code);
        assert_eq!(retry_start(Phase::Code, false, true, Some(stop_reason::USAGE_LIMIT)), Phase::Code);
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-13T12:00:00+03:00").unwrap().with_timezone(&chrono::Utc);
        assert!(usage_limit_due(Some("2026-11-13T11:59:00+03:00"), now));
        assert!(!usage_limit_due(Some("2026-11-13T13:11:00+03:00"), now));
        assert!(usage_limit_due(None, now) && usage_limit_due(Some("bozuk"), now));
    }

    #[test]
    fn keeps_awake_only_while_work_is_live() {
        use super::keeps_awake;
        let job = |status: &str, retry_at: Option<&str>| -> Job { let mut j: Job = serde_json::from_value(serde_json::json!({
            "id": "j", "issue_id": "ABC-1", "title": "", "branch": "", "base_branch": "master", "worktree": "",
            "status": status, "message": "", "logs": [], "mr_url": null, "mr_iid": null, "ci_status": null,
            "session_id": "", "created_at": "", "updated_at": ""})).unwrap(); j.retry_at = retry_at.map(String::from); j };
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-13T12:00:00+03:00").unwrap().with_timezone(&chrono::Utc);
        assert!(!keeps_awake(&[], now));
        assert!(!keeps_awake(&[job("done", None), job("needs_attention", None), job("awaiting_approval", None)], now));
        assert!(keeps_awake(&[job("done", None), job("coding", None)], now));
        assert!(keeps_awake(&[job("watching_ci", None)], now));
        assert!(keeps_awake(&[job(WAITING_LIMIT, Some("2026-11-13T13:11:00+03:00"))], now));
        assert!(!keeps_awake(&[job(WAITING_LIMIT, Some("2026-11-16T17:01:00+03:00"))], now));
        // Eski state.json (retry_at yok) yüklenir.
        assert_eq!(job("done", None).retry_at, None);
    }

    fn crit(criterion: &str, status: &str, evidence: &str) -> CriterionCheck {
        CriterionCheck { criterion: criterion.into(), status: status.into(), evidence: evidence.into() }
    }

    #[test]
    fn missing_criteria_table_gets_one_free_round() {
        // Eski şemayla (criteria'sız) rapor veren, yeni ikiliyle sürdürülen iş: ilk eksiksizlik turu hak yemez.
        assert!(completeness_round_is_free(&[], false));
        assert!(!completeness_round_is_free(&[], true));
        // Çizelge varsa eksikleri her zaman hak yer.
        let table = vec![CriterionCheck { criterion: "200 döner".into(), status: "not_met".into(), ..Default::default() }];
        assert!(!completeness_round_is_free(&table, false));
        // Eski state.json'daki iş (alan yok) ücretsiz turu kullanmamış sayılır.
        let job: Job = serde_json::from_str(r#"{"id":"j","issue_id":"ABC-815","title":"t","branch":"b","base_branch":"master","worktree":"/w","status":"fixing","message":"m","logs":[],"mr_url":null,"mr_iid":null,"ci_status":null,"session_id":"s","created_at":"c","updated_at":"u","fix_round":1}"#).unwrap();
        assert!(!job.criteria_grace_used && job.fix_round == 1);
    }

    #[test]
    fn criteria_rejects_unmet_unproven_and_unexplained_items() {
        assert_eq!(criteria_problems(&[]).len(), 1);
        let ok = [crit("Sipariş onayı iki yerden de gider", "met", "`send_order_confirmation` orders/router.py ve account/service.py; test_confirmation_twice"),
            crit("Staging'de SMTP ile gönderim", "deferred", "canlı SMTP yalnız staging'de var, yerelde sahte posta kutusu")];
        assert!(criteria_problems(&ok).is_empty());
        let bad = [crit("A", "met", "yapıldı"), crit("B", "not_met", ""), crit("C", "deferred", " "), crit("D", "partial", "x"), crit(" ", "met", "uzun ve somut bir kanıt metni")];
        let problems = criteria_problems(&bad);
        assert_eq!(problems.len(), 5);
        assert!(problems[0].contains("ölçüt 1 (A)") && problems[0].contains("somut kanıt yok"));
        assert!(problems[1].contains("karşılanmadı"));
        assert!(problems[2].contains("`deferred`"));
        assert!(problems[3].contains("geçersiz durum `partial`"));
        assert!(problems[4].contains("metin boş"));
        // Genel söz uzun olsa da kanıt değildir.
        assert_eq!(criteria_problems(&[crit("E", "met", "Testler geçti.")]).len(), 1);
    }

    #[test]
    fn criteria_table_goes_into_mr_description_after_rule_evidence() {
        assert!(criteria_section(&[]).is_none());
        let long = "x".repeat(300);
        let table = criteria_section(&[crit("Liste | tablo seçimi", "met", &long), crit("Canlı", "deferred", "staging")]).unwrap();
        assert!(table.starts_with("## Kabul ölçütleri\n\n| # | Ölçüt | Durum | Kanıt |"));
        assert!(table.contains("| 1 | Liste / tablo seçimi | karşılandı | "));
        assert!(table.contains("| 2 | Canlı | ertelendi | staging |"));
        assert!(table.lines().nth(4).unwrap().chars().count() < 160);
        let many: Vec<CriterionCheck> = (0..17).map(|i| crit(&format!("ö{}", i), "met", "kanıt metni burada")).collect();
        assert!(criteria_section(&many).unwrap().contains("| … | ve 2 ölçüt daha | | |"));
        let report = ClaudeReport { criteria: vec![crit("Ölçüt", "met", "kanıt metni burada")],
            rule_evidence: Some(RuleEvidence { exempt: Some("taşıma".into()), ..Default::default() }), ..Default::default() };
        let text = mr_description(&issue(), &report, &[], "master", 10, &[], &[], 400);
        let (karne, table, tests) = (text.find("## Karne kanıtı").unwrap(), text.find("## Kabul ölçütleri").unwrap(), text.find("## Test kanıtı").unwrap());
        assert!(karne == 0 && karne < table && table < tests);
        // Eski rapor (çizelgesiz) bölümsüz üretilir.
        assert!(!mr_description(&issue(), &ClaudeReport::default(), &[], "master", 1, &[], &[], 400).contains("Kabul ölçütleri"));
        // Eski state.json'daki rapor (criteria alanı yok) yüklenir.
        let old: ClaudeReport = serde_json::from_str(r#"{"status":"done","files":["a.py"]}"#).unwrap();
        assert!(old.criteria.is_empty() && old.split_plan.is_none());
    }

    #[test]
    fn test_files_need_a_real_run_that_covers_them() {
        assert!(is_test_file("backend/tests/unit/checkout/test_router.py"));
        assert!(is_test_file("backend/app/x_test.py"));
        assert!(is_test_file("frontend/src/features/checkout/__tests__/Checkout.test.tsx"));
        assert!(is_test_file("frontend/src/a.spec.ts"));
        assert!(!is_test_file("backend/tests/conftest.py"));
        assert!(!is_test_file("frontend/e2e/a11y.spec.ts"));
        assert!(!is_test_file("frontend/src/testing/utils.ts"));
        let run = |command: &str, result: &str| TestRun { command: command.into(), result: result.into() };
        let files: Vec<String> = ["backend/tests/unit/checkout/test_router.py", "backend/tests/integration/auth/test_idor.py",
            "frontend/src/features/checkout/__tests__/Checkout.test.tsx", "frontend/src/features/cart/__tests__/Cart.test.tsx"]
            .iter().map(|s| s.to_string()).collect();
        let runs = [
            run("bash /c/pytest.sh . tests/unit/checkout -q -p no:cacheprovider -o addopts=\"\"", "12 passed"),
            run("cd frontend && npx vitest run src/features/checkout/__tests__/Checkout.test.tsx && npx tsc --noEmit", "Tests 4 passed"),
            run("bash /c/pytest.sh . tests/integration/auth/test_idor.py::test_x", "koşulamadı: ALTYAPI HATASI: stack kalkmadı"),
        ];
        let missing = tests_without_run_evidence(&files, &runs);
        assert_eq!(missing, vec!["backend/tests/integration/auth/test_idor.py".to_string(), "frontend/src/features/cart/__tests__/Cart.test.tsx".to_string()]);
        assert!(unrun_tests_blamed_on_infra(&missing, &runs));
        assert!(!unrun_tests_blamed_on_infra(&missing, &runs[..2]));
        assert!(!unrun_tests_blamed_on_infra(&missing, &[run("x", "koşulamadı: paket depoda yok")]));
        // Altyapı düşüşü başka bir dosyanın koşusundaysa kanıtı eksik dosya için onarım açılmaz.
        let only_ds = vec!["frontend/src/features/cart/__tests__/Cart.test.tsx".to_string()];
        assert!(!unrun_tests_blamed_on_infra(&only_ds, &runs));
        // Paket betiği takma adları da koşucu sayılır.
        assert!(command_covers("cd frontend && npm test", "frontend/src/a.test.ts"));
        assert!(command_covers("npm run test -- src/features/checkout", "frontend/src/features/checkout/__tests__/Checkout.test.tsx"));
        assert!(command_covers("pnpm test features/checkout/__tests__/Checkout.test.tsx", "frontend/src/features/checkout/__tests__/Checkout.test.tsx"));
        assert!(!command_covers("pnpm test features/search", "frontend/src/features/checkout/__tests__/Checkout.test.tsx"));
        assert!(!command_covers("npm test", "backend/tests/unit/test_a.py"));
        assert!(!command_covers("npm run build", "frontend/src/a.test.ts"));
        // Yolsuz koşu alanın tüm takımını kapsar; pytest.sh yolsuz tests/unit koşar; alan karışmaz.
        assert!(command_covers("cd frontend && npx vitest run", "frontend/src/a.test.ts"));
        assert!(!command_covers("cd frontend && npx vitest run", "backend/tests/unit/test_a.py"));
        assert!(command_covers("bash /c/pytest.sh .", "backend/tests/unit/x/test_a.py"));
        assert!(!command_covers("bash /c/pytest.sh .", "backend/tests/integration/test_a.py"));
        assert!(command_covers("python -m pytest backend/tests/unit/x/test_a.py -q", "backend/tests/unit/x/test_a.py"));
        assert!(command_covers("npx vitest run features/checkout", "frontend/src/features/checkout/__tests__/Checkout.test.tsx"));
        assert!(!command_covers("npx tsc --noEmit", "frontend/src/a.test.ts"));
        assert!(!command_covers("bash /c/pytest.sh . tests/unit/sql", "backend/tests/unit/checkout/test_a.py"));
    }

    #[test]
    fn short_but_concrete_evidence_is_accepted() {
        let check = |status: &str, evidence: &str| CriterionCheck { criterion: "Davet e-postası iki yerden de gider".into(), status: status.into(), evidence: evidence.into() };
        assert!(criteria_problems(&[check("met", "test_a.py")]).is_empty());
        assert!(criteria_problems(&[check("met", "`a/b.ts`")]).is_empty());
        assert!(criteria_problems(&[check("deferred", "staging")]).is_empty());
        assert!(criteria_problems(&[check("deferred", "Canlı")]).is_empty());
        assert_eq!(criteria_problems(&[check("met", "tamam")]).len(), 1);
        assert_eq!(criteria_problems(&[check("met", "x.py")]).len(), 0);
        assert_eq!(criteria_problems(&[check("met", ".py")]).len(), 1);
        assert_eq!(criteria_problems(&[check("deferred", "sonra")]).len(), 1);
    }

    #[test]
    fn exhausted_completeness_stop_carries_the_gaps() {
        let gaps = vec!["ölçüt 2 (davet): karşılanmadı".to_string(), "koşu kanıtı yok: `a.test.ts`".to_string()];
        let message = fix_rounds_exhausted_message(3, 3, &gaps);
        assert_eq!(message, "Düzeltme hakkı bitti (3/3). Eksikler: ölçüt 2 (davet): karşılanmadı; koşu kanıtı yok: `a.test.ts`");
        assert_eq!(incomplete_gaps(&message), "ölçüt 2 (davet): karşılanmadı; koşu kanıtı yok: `a.test.ts`");
        assert_eq!(fix_rounds_exhausted_message(3, 3, &[]), "Düzeltme hakkı bitti (3/3).");
        // Eski biçimli durma mesajı (eksik listesi yok) olduğu gibi kalır.
        assert_eq!(incomplete_gaps("Düzeltme hakkı bitti (3/3)."), "Düzeltme hakkı bitti (3/3).");
    }

    #[test]
    fn incomplete_report_resumes_claude_and_resets_fix_rounds() {
        assert_eq!(retry_start(Phase::Code, false, true, Some(stop_reason::INCOMPLETE)), Phase::Code);
        assert_eq!(retry_start(Phase::Code, false, true, None), Phase::LocalChecks);
        assert_eq!(rounds_reset_on_retry(Some(stop_reason::INCOMPLETE)), (true, false, false));
        assert!(blocked_reason_is_infra("koşulamadı: ALTYAPI HATASI: Docker çalışmıyor"));
    }
}

#[cfg(test)]
mod r4_tests {
    use super::*;
    use serde_json::json;

    fn j(name: &str, tests: &[&str]) -> (String, Vec<String>) { (name.into(), tests.iter().map(|t| t.to_string()).collect()) }

    #[test]
    fn base_broken_non_test_job_matches_by_name() {
        // Contract-drift tabanda da düşüyordu; testsiz job eskiden hep yeniden koşu ve düzeltme turu açtırıyordu.
        let ours = vec![j("contract-drift", &[])];
        assert_eq!(base_broken_jobs(&ours, &[j("contract-drift", &[]), j("lint", &[])]), Some(vec!["contract-drift".to_string()]));
        assert_eq!(base_broken_jobs(&ours, &[j("lint", &[])]), None);
        assert_eq!(base_broken_jobs(&ours, &[]), None);
        assert_eq!(base_broken_jobs(&[], &[j("contract-drift", &[])]), None);
    }

    #[test]
    fn base_broken_test_job_needs_every_test_on_base() {
        let base = vec![j("backend-unit", &["tests/unit/test_a.py::test_one"]), j("contract-drift", &[])];
        assert!(base_broken_jobs(&[j("backend-unit", &["tests/unit/test_a.py::test_one"])], &base).is_some());
        // Bir test bu işe ait: bekleme yok, düzeltme turu açılır.
        assert_eq!(base_broken_jobs(&[j("backend-unit", &["tests/unit/test_a.py::test_one", "tests/unit/test_b.py::test_x"])], &base), None);
        // Job'lardan biri tabanda yeşil: bekleme yok.
        assert_eq!(base_broken_jobs(&[j("contract-drift", &[]), j("frontend-unit", &[])], &base), None);
        // Aynı adlı iki job tek ad olarak döner.
        assert_eq!(base_broken_jobs(&[j("contract-drift", &[]), j("contract-drift", &[])], &base), Some(vec!["contract-drift".to_string()]));
    }

    #[test]
    fn closed_mr_stops_only_base_wait() {
        assert!(stops_on_mr_close("base_broken"));
        for status in ["done", "awaiting_approval", "needs_attention", "waiting_limit", "watching_ci", "stopped"] {
            assert!(!stops_on_mr_close(status), "{}", status);
        }
    }

    #[test]
    fn base_broken_test_job_without_names_is_not_base() {
        // Tabanda belli testler düşüyor, bizde test adı çıkmıyor (içe aktarma ya da toplama hatası): job'u bu iş kırmış
        // olabilir, bekleme yok.
        let base = vec![j("backend-unit", &["tests/unit/test_x.py::t"])];
        assert_eq!(base_broken_jobs(&[j("backend-unit", &[])], &base), None);
        // Tersi: bizde test adı var, tabanda yok.
        assert_eq!(base_broken_jobs(&[j("backend-unit", &["tests/unit/test_x.py::t"])], &[j("backend-unit", &[])]), None);
    }

    #[test]
    fn base_recovery_needs_newer_green_pipeline_with_the_job() {
        let waited = vec!["contract-drift".to_string()];
        let green = vec![json!({"name": "contract-drift", "status": "success"}), json!({"name": "lint", "status": "failed"})];
        assert!(base_recovered(&waited, 100, 101, &green));
        assert!(!base_recovered(&waited, 100, 100, &green), "aynı pipeline düzelme sayılmaz");
        assert!(!base_recovered(&waited, 100, 101, &[json!({"name": "contract-drift", "status": "failed"})]));
        assert!(!base_recovered(&waited, 100, 101, &[json!({"name": "lint", "status": "success"})]), "job koşmadıysa beklenir");
        assert!(!base_recovered(&[], 100, 101, &green));
    }

    #[test]
    fn base_broken_status_is_a_wait_not_a_flow() {
        assert_eq!(resume_phase_for_status(BASE_BROKEN), Phase::SyncBase);
        assert!(!ACTIVE_STATUSES.contains(&BASE_BROKEN), "açılışta needs_attention'a çevrilmemeli");
        assert!(!counts_in_flow(BASE_BROKEN));
        assert!(can_close(BASE_BROKEN) && closes_on_merge(BASE_BROKEN));
        assert!(!resumes_on_start(BASE_BROKEN));
        let note = base_broken_note("master", 1200, &["contract-drift".into()], "Slipway");
        assert!(note.contains("contract-drift") && note.contains("#1200") && !note.contains('\u{2014}'));
    }

    #[test]
    fn base_broken_job_record_is_optional_in_old_state() {
        let job: Job = serde_json::from_value(json!({"id": "1", "issue_id": "ABC-1", "title": "t", "branch": "b", "base_branch": "master",
            "worktree": "", "status": "done", "message": "", "logs": [], "mr_url": null, "mr_iid": null, "ci_status": null,
            "session_id": "", "created_at": "", "updated_at": ""})).unwrap();
        assert_eq!(job.base_broken, None);
        let record: BaseBroken = serde_json::from_value(json!({"jobs": ["contract-drift"]})).unwrap();
        assert_eq!(record.base_pipeline, 0);
    }

    #[test]
    fn queued_retry_pipeline_does_not_inherit_running_time() {
        // #10 koştu, düştü; yeniden başlatılan #11 kuyrukta: #10'un koşma süresi #11'e sayılmaz.
        let started = Some((10u64, 5u32));
        assert_eq!(running_since_next(started, 10, PipelineClass::Running, 9), Some((10, 5)));
        assert_eq!(running_since_next(started, 11, PipelineClass::Pending, 9), None);
        assert_eq!(running_since_next(None, 11, PipelineClass::Pending, 9), None);
        assert_eq!(running_since_next(None, 11, PipelineClass::Running, 12), Some((11, 12)));
        assert_eq!(running_since_next(started, 11, PipelineClass::Running, 12), Some((11, 12)));
        // Aynı pipeline'ın bitmiş durumu süreyi korur (son bakış için).
        assert_eq!(running_since_next(started, 10, PipelineClass::Failed, 9), Some((10, 5)));
        // Kuyrukta bekleme sınırı tüketmez; yalnız koşma süresi sayılır.
        let limit = Duration::from_secs(90 * 60);
        assert!(!pipeline_wait_exceeded(None, Duration::from_secs(150 * 60), limit));
    }
}

// ── Kalıntı temizliği (R5) ───────────────────────────────────────────────
// Silme kararı yalnız burada verilir; lib.rs yalnız gerçekleri toplar ve planı uygular. Kurallar:
// iş kaydı `done`/`closed` olmalı ve iş o anda koşmamalı; işin her MR'ı GitLab'den `merged`/`closed` okunmuş olmalı
// (açık ya da okunamayan MR'da hiçbir şeye dokunulmaz); worktree yolu worktree kökünün doğrudan altında ve adı iş
// kimliği olmalı. Kirli ağaç ya da push edilmemiş commit: MR birleştiyse önce yama saklanır, birleşmeden kapandıysa
// hiç silinmez. Durum dosyası okunamadıysa hiçbir şey silinmez.

/// GitLab MR durumu (`state`). `locked` birleşme sürüyor demek, açık sayılır; tanınmayan değer okunamamış sayılır.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MrState { Open, Merged, Closed, Unknown }

impl MrState {
    pub fn from_change(state: &CrState) -> MrState {
        match state {
            CrState::Merged => MrState::Merged,
            CrState::Closed => MrState::Closed,
            CrState::Open | CrState::Locked => MrState::Open,
            CrState::Other(_) => MrState::Unknown,
        }
    }
    #[cfg(test)]
    pub fn from_gitlab(state: Option<&str>) -> MrState {
        Self::from_change(&crate::gitlab::cr_state(state))
    }
}

/// Temizlik kararı için bir iş kaydının toplanmış hâli.
#[derive(Clone, Debug)]
pub struct CleanupJob {
    pub issue_id: String,
    pub status: String,
    /// İş kaydındaki worktree yolu (ham, gerekçe metni için).
    pub worktree: String,
    /// Var olan worktree'nin kanonik (sembolik bağları çözülmüş) yolu; klasör yoksa `None`.
    pub worktree_real: Option<PathBuf>,
    pub branch: String,
    pub branch_exists: bool,
    pub mr_iid: Option<u64>,
    pub mr: MrState,
    /// Slipway bu iş için o anda bir adım koşuyor (görev ya da iptal bayrağı var).
    pub busy: bool,
    /// Worktree'de kaydedilmemiş değişiklik: `None` = okunamadı. Klasör yoksa `Some(false)`.
    pub dirty: Option<bool>,
    /// MR'ın son hâlinde olmayan yerel commit: `None` = okunamadı. Yerel dal ve worktree yoksa `Some(false)`.
    pub unpushed: Option<bool>,
    /// Worktree klasörü var ama `.git` dosyasının gösterdiği git kaydı yok (kayıt silinmiş): yama alınamaz.
    pub orphan: bool,
}

/// Bir Docker compose projesi: en yeni konteynerinin oluşturulma zamanı (okunamadıysa `None`).
#[derive(Clone, Debug)]
pub struct StackInfo { pub project: String, pub newest: Option<chrono::DateTime<chrono::Utc>> }

/// Uygulama veri klasöründeki `checks/` girdisi: koşu klasörü, eski düz koşu dosyası, yama, arşiv ya da başıboş dosya.
#[derive(Clone, Debug)]
pub struct AppCheckEntry { pub path: PathBuf, pub is_dir: bool, pub modified: Option<chrono::DateTime<chrono::Utc>> }

/// Worktree kökündeki `.baseline-*` / `.bench-*` klasörü (kanonik yol) ve değişme zamanı.
#[derive(Clone, Debug)]
pub struct LeftoverDir { pub path: PathBuf, pub modified: Option<chrono::DateTime<chrono::Utc>> }

#[derive(Clone, Debug)]
pub struct CleanupInput {
    /// Worktree kökü ve ana klon, kanonik yollar.
    pub root: PathBuf,
    pub repo: PathBuf,
    /// state.json okunup çözümlendi. Değilse iş kayıtları eksik olabilir; hiçbir şey silinmez.
    pub state_ok: bool,
    pub jobs: Vec<CleanupJob>,
    pub stacks: Vec<StackInfo>,
    pub dirs: Vec<LeftoverDir>,
    /// Profilin `artifact_prefix`'i (varsayılan `slipway`): `.<önek>-checks` klasörü ve `<önek>-<iş>` yığınları.
    pub prefix: String,
    /// `<root>/.<önek>-checks/{review,visual,runs,logs}` altındaki girdiler.
    pub check_files: Vec<PathBuf>,
    /// `<root>/.<önek>-checks/npm-cache` altındaki klasörler (kanonik yol, sembolik bağ değil).
    pub npm_cache: Vec<LeftoverDir>,
    /// Bitmemiş işlerin worktree'sinde kullanılan npm önbellek anahtarları (ör. `frontend/node_modules/.slipway-key`).
    pub npm_active_keys: Vec<String>,
    /// Uygulama veri klasöründeki `checks/` (kanonik) ve doğrudan altındaki girdiler (sembolik bağlar alınmaz).
    pub app_checks_dir: PathBuf,
    pub app_checks: Vec<AppCheckEntry>,
    pub bench_enabled: bool,
    pub now: chrono::DateTime<chrono::Utc>,
    /// Yalnız bu işin kalıntıları (iş kapanınca); `None` = tam süpürme.
    pub only_issue: Option<String>,
}

/// Silmeden önce kaydedilmemiş işin nasıl saklanacağı.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LeftoverSave {
    /// Saklanacak bir şey yok (temiz ağaç).
    Nothing,
    /// `checks/<iş>-kalinti.patch`: durum, MR'da olmayan commit'ler ve fark.
    Patch,
    /// `checks/<iş>-kalinti.tar.gz`: git kaydı kayıp; klasör (bağımlılık klasörleri hariç) arşivlenir.
    Archive,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorktreeRemoval {
    pub issue_id: String,
    /// Silinecek worktree (kanonik); klasör yoksa `None` (yalnız dal, yığın ve dosyalar).
    pub path: Option<PathBuf>,
    /// Silinecek yerel dal; güvenli ad değilse ya da yoksa `None`.
    pub branch: Option<String>,
    /// Silmeden önce saklanacak olan: yama (kirli ağaç, push edilmemiş commit ya da okunamadı) ya da arşiv.
    pub save: LeftoverSave,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CleanupPlan {
    pub worktrees: Vec<WorktreeRemoval>,
    pub stacks: Vec<String>,
    pub dirs: Vec<PathBuf>,
    pub check_files: Vec<PathBuf>,
    /// Dokunulmayanlar ve nedeni (günlük ve arayüz için).
    pub kept: Vec<String>,
    /// Git kaydı kayıp worktree'si olan ama dokunulmayan işler (MR açık ya da durumu okunamadı): iş günlüğüne uyarı.
    pub orphans_kept: Vec<String>,
    /// Silinecek npm önbellek girdileri (`<root>/.<önek>-checks/npm-cache/<anahtar>`).
    pub npm_cache: Vec<PathBuf>,
    /// Silinecek `checks/` girdileri: bitmiş işin eski koşuları ve başıboş dosyalar.
    pub app_checks: Vec<PathBuf>,
}

const STACK_STALE_HOURS: i64 = 6;
const BENCH_STALE_DAYS: i64 = 7;
const BASELINES_KEPT: usize = 2;
const NPM_CACHE_KEPT: usize = 2;
/// Bitmiş işin `checks/` altında kalan en yeni koşu sayısı.
const CHECK_RUNS_KEPT: usize = 2;
/// `checks/` altında hiçbir işin koşusu olmayan dosya bu kadar eskiyse silinir.
const STRAY_CHECK_FILE_HOURS: i64 = 24;
/// Yarım kalmış önbellek kurulumu (`<anahtar>.tmp`) bu kadar eskiyse silinir.
const NPM_TMP_STALE_HOURS: i64 = 24;
/// `<kök>/.<önek>-checks` altında işe ait girdilerin klasörleri. `logs` altında yalnız `deps-<iş>` (deps.sh) sayılır.
pub const CHECK_SUBDIRS: &[&str] = &["review", "visual", "runs", "logs"];

/// Kontrol betiklerinin worktree kökünde yazdığı klasör: `<kök>/.<önek>-checks`.
pub fn checks_work_dir(root: &Path, prefix: &str) -> PathBuf { root.join(format!(".{}-checks", prefix)) }

/// Kontrol betiklerinin işe verdiği compose proje adı (`<önek>-<worktree adı>`, küçük harf, harf/rakam
/// dışı `-`). `pytest.sh` buna `-claude` ekler. Önek profilin `artifact_prefix`'i.
pub fn compose_project(prefix: &str, issue_id: &str) -> String {
    let slug: String = issue_id.chars().map(|c| { let c = c.to_ascii_lowercase(); if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' } }).collect();
    format!("{}-{}", prefix, slug)
}

/// `docker ps --format '{{.CreatedAt}}'` çıktısı: "2026-11-13 13:55:05 +0300 +03".
pub fn parse_docker_created(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let head: Vec<&str> = text.split_whitespace().take(3).collect();
    if head.len() < 3 { return None; }
    chrono::DateTime::parse_from_str(&head.join(" "), "%Y-%m-%d %H:%M:%S %z").ok().map(|t| t.with_timezone(&chrono::Utc))
}

/// Mutlak ve yalnız düz bileşenli yol: metinde "." ya da ".." parçası, boş parça (`//`) ya da sondaki `/` yok.
/// `Path::components` aradaki "."yı yuttuğu için metin üzerinden bakılır.
fn plain_absolute(path: &Path) -> bool {
    let Some(text) = path.to_str() else { return false };
    let Some(rest) = text.strip_prefix('/') else { return false };
    rest.is_empty() || rest.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

/// `path`, `root`'un doğrudan alt klasörüyse adını verir. Yol birleştirme ya da ".." ile kökten kaçan, kökün kendisi
/// ya da daha derindeki yollar reddedilir.
pub fn direct_child_name<'a>(root: &Path, path: &'a Path) -> Option<&'a str> {
    if !plain_absolute(root) || !plain_absolute(path) || root.parent().is_none() { return None; }
    if path.parent() != Some(root) { return None; }
    path.file_name()?.to_str().filter(|n| !n.is_empty())
}

/// İş worktree'si olarak silinebilir yol: kökün doğrudan altında, adı iş kimliğine eşit, ana klon değil.
pub fn is_job_worktree_path(root: &Path, repo: &Path, path: &Path, issue_id: &str) -> bool {
    direct_child_name(root, path) == Some(issue_id) && path != repo && !repo.starts_with(path) && !issue_id.is_empty()
}

/// Silinebilecek yerel dal adı: iş kimliğini taşır, git ref kurallarına uyar, seçenek gibi başlamaz.
pub fn deletable_branch(branch: &str, issue_id: &str) -> bool {
    !branch.is_empty() && !issue_id.is_empty() && branch.contains(issue_id) && !branch.starts_with('-') && !branch.contains("..")
        && !branch.contains("@{") && !branch.ends_with('/') && !branch.ends_with(".lock")
        && branch.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

/// Bir girdinin bu işe ait olup olmadığı: ad iş kimliğinin kendisi ya da `<iş>-…` (ABC-57, ABC-575'i kapsamaz).
fn belongs_to(name: &str, issue_id: &str) -> bool {
    name == issue_id || name.strip_prefix(issue_id).is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.'))
}

/// `<root>/.<önek>-checks/<review|visual|runs>/<ad>` ya da `<root>/.<önek>-checks/logs/deps-<ad>` girdisinin iş adı.
fn check_entry_name<'a>(root: &Path, prefix: &str, path: &'a Path) -> Option<&'a str> {
    let parent = path.parent()?;
    let sub = direct_child_name(&checks_work_dir(root, prefix), parent)?;
    if !CHECK_SUBDIRS.contains(&sub) { return None; }
    let name = direct_child_name(parent, path)?;
    if sub == "logs" { name.strip_prefix("deps-").filter(|n| !n.is_empty()) } else { Some(name) }
}

fn safe_project_name(prefix: &str, project: &str) -> bool {
    project.starts_with(&format!("{}-", prefix)) && project.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// İşin silinebilecek kalıntısı var mı (MR durumunu GitLab'den sormaya değer mi).
pub fn has_leftovers(job: &CleanupJob, stacks: &[StackInfo], check_files: &[PathBuf], root: &Path, prefix: &str) -> bool {
    let project = compose_project(prefix, &job.issue_id);
    job.worktree_real.is_some() || job.branch_exists
        || stacks.iter().any(|s| s.project == project || s.project == format!("{}-claude", project))
        || check_files.iter().any(|p| check_entry_name(root, prefix, p).is_some_and(|n| belongs_to(n, &job.issue_id)))
}

/// MR durumu GitLab'den sorulacak işler: bütün kayıtları bitmiş ve boşta, en az bir kaydında kalıntı var.
/// Planda işin her kaydının MR'ı bilinmeli; bu yüzden çağıran bu işlerin bütün kayıtlarının MR'ını sorar.
pub fn issues_with_leftovers(jobs: &[CleanupJob], only_issue: Option<&str>, leftover: impl Fn(&CleanupJob) -> bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for job in jobs {
        if only_issue.is_some_and(|only| only != job.issue_id) || out.contains(&job.issue_id) { continue; }
        let records: Vec<&CleanupJob> = jobs.iter().filter(|j| j.issue_id == job.issue_id).collect();
        if records.iter().any(|j| j.busy || !matches!(j.status.as_str(), "done" | "closed")) { continue; }
        if records.iter().any(|j| leftover(j)) { out.push(job.issue_id.clone()); }
    }
    out
}

/// İşin kalıntıları silinebilir mi; silinemezse nedeni.
fn issue_verdict(input: &CleanupInput, jobs: &[&CleanupJob]) -> Result<WorktreeRemoval, String> {
    let issue_id = jobs[0].issue_id.clone();
    if let Some(job) = jobs.iter().find(|j| j.busy || !matches!(j.status.as_str(), "done" | "closed")) {
        return Err(format!("iş etkin ya da bekliyor ({})", job.status));
    }
    if jobs.iter().any(|j| j.mr_iid.is_none()) { return Err("işin MR'ı yok".into()); }
    if jobs.iter().any(|j| j.mr == MrState::Open) { return Err("MR açık".into()); }
    if jobs.iter().any(|j| j.mr == MrState::Unknown) { return Err("MR durumu GitLab'den okunamadı".into()); }
    let merged = jobs.iter().all(|j| j.mr == MrState::Merged);
    let mut path = None;
    for job in jobs {
        let Some(real) = job.worktree_real.as_ref() else { continue };
        if !is_job_worktree_path(&input.root, &input.repo, real, &issue_id) {
            return Err(format!("worktree yolu worktree kökünün altında değil: {}", job.worktree));
        }
        match &path { Some(p) if p != real => return Err("işin birden çok worktree'si var".into()), _ => path = Some(real.clone()) }
    }
    // Git kaydı kayıp worktree'den yama alınamaz (eskiden her süpürmede "git kaydı okunamadı" hatasıyla kalıyordu).
    // MR birleşmiş ya da kapalı: klasör önce arşivlenir (ucuz; birleşmişte de kaydedilmemiş iş olabilir), sonra silinir.
    // Dal bu turda kalır; klasör gidince sonraki süpürme dalı ana klondan olağan yolla (gerekirse yamayla) temizler.
    if path.is_some() && jobs.iter().any(|j| j.worktree_real.is_some() && j.orphan) {
        return Ok(WorktreeRemoval { issue_id, path, branch: None, save: LeftoverSave::Archive });
    }
    let clean = jobs.iter().all(|j| j.dirty == Some(false) && j.unpushed == Some(false));
    if !merged && !clean { return Err("MR birleşmeden kapandı ve kaydedilmemiş değişiklik var ya da okunamadı".into()); }
    let branch = jobs.iter().find(|j| j.branch_exists && deletable_branch(&j.branch, &issue_id)).map(|j| j.branch.clone());
    Ok(WorktreeRemoval { issue_id, path, branch, save: if clean { LeftoverSave::Nothing } else { LeftoverSave::Patch } })
}

/// Worktree'deki `.git` dosyasının (`gitdir: <yol>`) gösterdiği git kaydı. Göreli yol worktree'ye göre çözülür.
pub fn gitdir_target(worktree: &Path, dot_git: &str) -> Option<PathBuf> {
    let target = dot_git.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
    if target.is_empty() { return None; }
    let target = Path::new(target);
    Some(if target.is_absolute() { target.to_path_buf() } else { worktree.join(target) })
}

/// Git kaydı kayıp worktree uyarısı: iş başına günde en çok bir kez.
pub fn orphan_warning_due(last: Option<chrono::DateTime<chrono::Utc>>, now: chrono::DateTime<chrono::Utc>) -> bool {
    last.is_none_or(|t| now - t >= chrono::Duration::hours(24))
}

/// Kalıntı temizliği planı. Hiçbir şeyi silmez; neyin silineceğini ve neyin neden bırakıldığını söyler.
pub fn cleanup_plan(input: &CleanupInput) -> CleanupPlan {
    let mut plan = CleanupPlan::default();
    if !input.state_ok {
        plan.kept.push("İş kayıtları (state.json) okunamadı; hiçbir şey silinmedi.".into());
        return plan;
    }
    if !plain_absolute(&input.root) || input.root.parent().is_none() {
        plan.kept.push(format!("Worktree kökü güvenli değil: {}", input.root.display()));
        return plan;
    }
    let mut issues: Vec<&str> = Vec::new();
    for job in &input.jobs { if !issues.contains(&job.issue_id.as_str()) { issues.push(&job.issue_id); } }
    let mut owned_projects: HashSet<String> = HashSet::new();
    for issue_id in issues {
        let project = compose_project(&input.prefix, issue_id);
        owned_projects.insert(project.clone());
        owned_projects.insert(format!("{}-claude", project));
        if input.only_issue.as_deref().is_some_and(|only| only != issue_id) { continue; }
        let jobs: Vec<&CleanupJob> = input.jobs.iter().filter(|j| j.issue_id == issue_id).collect();
        if jobs.iter().all(|j| !j.busy && matches!(j.status.as_str(), "done" | "closed")) {
            plan.app_checks.extend(app_checks_job_prune(&input.app_checks_dir, &input.app_checks, issue_id));
        }
        if !jobs.iter().any(|j| has_leftovers(j, &input.stacks, &input.check_files, &input.root, &input.prefix)) { continue; }
        match issue_verdict(input, &jobs) {
            Ok(removal) => {
                for stack in &input.stacks {
                    if (stack.project == project || stack.project == format!("{}-claude", project)) && safe_project_name(&input.prefix, &stack.project) {
                        plan.stacks.push(stack.project.clone());
                    }
                }
                plan.check_files.extend(input.check_files.iter()
                    .filter(|p| check_entry_name(&input.root, &input.prefix, p).is_some_and(|n| belongs_to(n, issue_id))).cloned());
                if removal.path.is_some() || removal.branch.is_some() { plan.worktrees.push(removal); }
            }
            Err(reason) => {
                if jobs.iter().any(|j| j.worktree_real.is_some() && j.orphan) { plan.orphans_kept.push(issue_id.to_string()); }
                plan.kept.push(format!("{}: {}", issue_id, reason));
            }
        }
    }
    if input.only_issue.is_some() { return plan; }
    // Sahibi olmayan yığınlar: hiçbir iş kaydının adı değil, 6 saatten eski. Ölçüm yığınları (`<önek>-bench*`) bench.sh'in.
    let (stack_prefix, bench_prefix) = (format!("{}-", input.prefix), format!("{}-bench", input.prefix));
    for stack in &input.stacks {
        if !stack.project.starts_with(&stack_prefix) || stack.project.starts_with(&bench_prefix) || owned_projects.contains(&stack.project) { continue; }
        if !safe_project_name(&input.prefix, &stack.project) { plan.kept.push(format!("{}: yığın adı beklenmedik", stack.project)); continue; }
        match stack.newest {
            Some(t) if input.now - t >= chrono::Duration::hours(STACK_STALE_HOURS) => plan.stacks.push(stack.project.clone()),
            Some(_) => plan.kept.push(format!("{}: sahibi yok ama {} saatten yeni", stack.project, STACK_STALE_HOURS)),
            None => plan.kept.push(format!("{}: oluşturulma zamanı okunamadı", stack.project)),
        }
    }
    // Taban ve ölçüm klasörleri yalnız hiçbir iş akışta değilken: koşan kontrol bunlardan birini kullanıyor olabilir.
    let flowing = input.jobs.iter().any(|j| j.busy || ACTIVE_STATUSES.contains(&j.status.as_str()));
    let mut baselines: Vec<&LeftoverDir> = Vec::new();
    for dir in &input.dirs {
        let Some(name) = direct_child_name(&input.root, &dir.path) else { plan.kept.push(format!("{}: kökün altında değil", dir.path.display())); continue };
        if flowing { continue; }
        if name.starts_with(".baseline-") { baselines.push(dir); }
        else if name.starts_with(".bench-") {
            if input.bench_enabled { continue; }
            match dir.modified {
                Some(t) if input.now - t >= chrono::Duration::days(BENCH_STALE_DAYS) => plan.dirs.push(dir.path.clone()),
                _ => {}
            }
        }
    }
    if flowing && !input.dirs.is_empty() { plan.kept.push("Taban ve ölçüm klasörleri: akışta iş var, sonraki süpürmeye kaldı.".into()); }
    // Değişme zamanı okunamayan taban klasörü silinmez ve en yeni sayılır.
    baselines.sort_by(|a, b| b.modified.map(|t| t.timestamp()).unwrap_or(i64::MAX).cmp(&a.modified.map(|t| t.timestamp()).unwrap_or(i64::MAX)));
    for dir in baselines.into_iter().skip(BASELINES_KEPT) {
        if dir.modified.is_some() { plan.dirs.push(dir.path.clone()); }
    }
    let known: Vec<&str> = input.jobs.iter().map(|j| j.issue_id.as_str()).collect();
    let active: Vec<&str> = input.jobs.iter().filter(|j| j.busy || !matches!(j.status.as_str(), "done" | "closed")).map(|j| j.issue_id.as_str()).collect();
    plan.app_checks.extend(app_checks_stray(&input.app_checks_dir, &input.app_checks, &known, &active, input.now));
    plan.npm_cache = npm_cache_prune(&checks_work_dir(&input.root, &input.prefix).join("npm-cache"), &input.npm_cache, &input.npm_active_keys, flowing, input.now);
    if flowing && !input.npm_cache.is_empty() { plan.kept.push("npm önbelleği: akışta iş var, sonraki süpürmeye kaldı.".into()); }
    plan
}

/// `checks/` koşu adı (`check_run_paths`): `<iş>-YYYYMMDD-HHMMSS[-deneme]`, eski düz dosyalarda `.json`/`.log` ekiyle.
/// Koşu adı ve sıralama anahtarı (zaman, deneme) döner; başka biçim (yama, arşiv, ölçüm günlüğü) `None`.
pub fn check_run_key<'a>(name: &'a str, issue_id: &str) -> Option<(&'a str, (&'a str, u32))> {
    if issue_id.is_empty() { return None; }
    let run = name.strip_suffix(".json").or_else(|| name.strip_suffix(".log")).unwrap_or(name);
    let rest = run.strip_prefix(issue_id)?.strip_prefix('-')?;
    let (stamp, attempt) = match rest.get(15..) {
        Some("") => (rest, 0),
        Some(tail) => (&rest[..15], tail.strip_prefix('-').filter(|n| !n.is_empty() && n.len() <= 3 && n.chars().all(|c| c.is_ascii_digit()))?.parse().ok()?),
        None => return None,
    };
    let bytes = stamp.as_bytes();
    let digits = |r: std::ops::Range<usize>| bytes[r].iter().all(u8::is_ascii_digit);
    if bytes.len() != 15 || bytes[8] != b'-' || !digits(0..8) || !digits(9..15) { return None; }
    Some((run, (stamp, attempt)))
}

/// Bitmiş işin `checks/` koşularından silinecekler: en yeni iki koşu (klasör ve aynı adlı eski `.json`/`.log`) kalır.
/// Yama ve arşiv (`-kalinti`), ölçüm günlükleri ve biçim dışı adlar hiç seçilmez.
pub fn app_checks_job_prune(checks_dir: &Path, entries: &[AppCheckEntry], issue_id: &str) -> Vec<PathBuf> {
    let mut runs: Vec<(&str, (&str, u32))> = Vec::new();
    let mut owned: Vec<(&Path, &str)> = Vec::new();
    for entry in entries {
        let Some(name) = direct_child_name(checks_dir, &entry.path) else { continue };
        if protected_check_name(name) { continue; }
        let Some((run, key)) = check_run_key(name, issue_id) else { continue };
        if !runs.iter().any(|(r, _)| *r == run) { runs.push((run, key)); }
        owned.push((&entry.path, run));
    }
    runs.sort_by(|a, b| b.1.cmp(&a.1));
    let old: Vec<&str> = runs.iter().skip(CHECK_RUNS_KEPT).map(|(r, _)| *r).collect();
    owned.into_iter().filter(|(_, run)| old.contains(run)).map(|(p, _)| p.to_path_buf()).collect()
}

/// `checks/` altında hiçbir kuralla silinmeyen ad: kalıntı yaması/arşivi ve ölçüm kanıtı (`-bench-`, `.dal.log`).
pub fn protected_check_name(name: &str) -> bool {
    name.contains("kalinti") || name.contains("-bench-") || name.ends_with(".dal.log")
}

/// `checks/` doğrudan altındaki başıboş dosyalar (ör. eski düzende kökte kalan `junit.unit.xml`): bir günden eski, adı
/// korunmayan (`protected_check_name`: kalıntı, ölçüm kanıtı), etkin bir işe ait olmayan ve kayıtlı bir işin koşusu olmayan (onlar `app_checks_job_prune`'un).
/// Klasörlere ve zamanı okunamayan dosyalara dokunulmaz.
pub fn app_checks_stray(checks_dir: &Path, entries: &[AppCheckEntry], known_issues: &[&str], active_issues: &[&str], now: chrono::DateTime<chrono::Utc>) -> Vec<PathBuf> {
    entries.iter().filter(|entry| {
        let Some(name) = direct_child_name(checks_dir, &entry.path) else { return false };
        !entry.is_dir && !protected_check_name(name)
            && !active_issues.iter().any(|issue| belongs_to(name, issue))
            && !known_issues.iter().any(|issue| check_run_key(name, issue).is_some())
            && entry.modified.is_some_and(|t| now - t >= chrono::Duration::hours(STRAY_CHECK_FILE_HOURS))
    }).map(|entry| entry.path.clone()).collect()
}

/// `lib.sh` `npm_cache_key` biçimi: 16 onaltılık karakter, `-v` ve Node ana sürümü (ör. `0123456789abcdef-v20`).
pub fn npm_cache_key_valid(key: &str) -> bool {
    let Some((hash, version)) = key.split_once("-v") else { return false };
    hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit()) && !version.is_empty() && version.chars().all(|c| c.is_ascii_digit())
}

/// npm önbelleği girdisinin türü (ada göre); biçim dışı ad `None`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NpmCacheEntry<'a> {
    /// `<anahtar>`: deps.sh'in kullandığı tamamlanmış girdi.
    Complete(&'a str),
    /// `<anahtar>.tmp`: yarım kalmış kurulum.
    Partial(&'a str),
    /// `<anahtar>.del-<zaman>`: Slipway silmek için adını değiştirdi; deps.sh bu adı hiç kullanmaz.
    Deleting(&'a str),
}

pub fn npm_cache_entry(name: &str) -> Option<NpmCacheEntry<'_>> {
    if let Some((key, stamp)) = name.split_once(".del-") {
        let ok = npm_cache_key_valid(key) && !stamp.is_empty() && stamp.chars().all(|c| c.is_ascii_digit());
        return ok.then_some(NpmCacheEntry::Deleting(key));
    }
    if let Some(key) = name.strip_suffix(".tmp") { return npm_cache_key_valid(key).then_some(NpmCacheEntry::Partial(key)); }
    npm_cache_key_valid(name).then_some(NpmCacheEntry::Complete(name))
}

/// Silmeden önce girdinin aynı klasörde alacağı ad (`rename` atomik; deps.sh yarım silinen ağacı kopyalayamaz).
pub fn npm_cache_doomed_name(name: &str, stamp: i64) -> Option<String> {
    match npm_cache_entry(name)? {
        NpmCacheEntry::Complete(key) | NpmCacheEntry::Partial(key) => Some(format!("{}.del-{}", key, stamp.max(0))),
        NpmCacheEntry::Deleting(_) => None,
    }
}

/// npm önbelleğinden silinecekler. Akışta iş varken hiçbiri (koşan `deps.sh` kopyalıyor olabilir). Tamamlanmış
/// girdilerden en yeni ikisi ve bitmemiş bir işin kullandığı anahtar kalır; değişme zamanı okunamayan kalır. Yarım
/// kalmış `<anahtar>.tmp` bir günden eskiyse silinir; yarıda kalmış silme (`.del-*`) her zaman sürdürülür, sayılmaz.
/// Adı bu biçimlerde olmayan ya da klasörün doğrudan altında olmayan hiçbir şeye dokunulmaz.
pub fn npm_cache_prune(cache_dir: &Path, entries: &[LeftoverDir], active_keys: &[String], flowing: bool, now: chrono::DateTime<chrono::Utc>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if flowing { return out; }
    let mut complete: Vec<&LeftoverDir> = Vec::new();
    for entry in entries {
        let Some(name) = direct_child_name(cache_dir, &entry.path) else { continue };
        match npm_cache_entry(name) {
            Some(NpmCacheEntry::Partial(_)) => {
                if entry.modified.is_some_and(|t| now - t >= chrono::Duration::hours(NPM_TMP_STALE_HOURS)) { out.push(entry.path.clone()); }
            }
            Some(NpmCacheEntry::Deleting(_)) => out.push(entry.path.clone()),
            Some(NpmCacheEntry::Complete(_)) => complete.push(entry),
            None => {}
        }
    }
    complete.sort_by(|a, b| b.modified.map(|t| t.timestamp()).unwrap_or(i64::MAX).cmp(&a.modified.map(|t| t.timestamp()).unwrap_or(i64::MAX)));
    for entry in complete.into_iter().skip(NPM_CACHE_KEPT) {
        let name = entry.path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if entry.modified.is_none() || active_keys.iter().any(|k| k == name) { continue; }
        out.push(entry.path.clone());
    }
    out
}

// ── İş kayıtlarının arşivi ────────────────────────────────────────────────
// state.json her değişimde baştan yazılıyor; bitmiş eski işler `state-archive.jsonl`'a taşınır (satır başı bir iş).

/// Bitmiş ve kalıntısı temizlenmiş iş kaydı bu kadar gün güncellenmediyse arşive taşınır.
pub const STATE_ARCHIVE_DAYS: i64 = 30;

/// Arşiv kararı için bir iş kaydının özeti.
#[derive(Clone, Debug)]
pub struct ArchiveCandidate {
    pub id: String,
    pub issue_id: String,
    pub status: String,
    /// RFC 3339; okunamazsa kayıt arşive taşınmaz.
    pub updated_at: String,
    pub busy: bool,
    /// Worktree, dal, yığın ya da `.<önek>-checks` girdisi duruyor (temizlik bitmedi).
    pub leftovers: bool,
    pub wait_for: Vec<String>,
    /// İş YouTrack'ten gelen güncel listede: kaydı kalmalı (yoksa otomatik başlatma onu yeni iş sanabilir).
    pub listed: bool,
}

/// Arşive taşınacak kayıtların kimlikleri. İş bütün kayıtlarıyla birlikte taşınır: hepsi bitmiş (done/closed), boşta,
/// kalıntısız, 30 günden eski ve YouTrack'ten gelen güncel listede değil. Kalan bir kaydın `wait_for` listesindeki iş taşınmaz (bağımlılık kaydını arar).
pub fn archivable_jobs(jobs: &[ArchiveCandidate], now: chrono::DateTime<chrono::Utc>) -> Vec<String> {
    let old_enough = |j: &ArchiveCandidate| chrono::DateTime::parse_from_rfc3339(&j.updated_at).ok()
        .is_some_and(|t| now - t.with_timezone(&chrono::Utc) >= chrono::Duration::days(STATE_ARCHIVE_DAYS));
    let mut issues: Vec<&str> = Vec::new();
    for job in jobs {
        if issues.contains(&job.issue_id.as_str()) || job.issue_id.is_empty() { continue; }
        let records: Vec<&ArchiveCandidate> = jobs.iter().filter(|j| j.issue_id == job.issue_id).collect();
        if records.iter().all(|j| matches!(j.status.as_str(), "done" | "closed") && !j.busy && !j.leftovers && !j.listed && old_enough(j)) {
            issues.push(&job.issue_id);
        }
    }
    // Kalan kayıtların beklediği işler taşınmaz; taşınmayan işin beklediği de kalır (sabitlenene kadar).
    loop {
        let before = issues.len();
        let needed: Vec<&str> = jobs.iter().filter(|j| !issues.contains(&j.issue_id.as_str()))
            .flat_map(|j| j.wait_for.iter().map(String::as_str)).collect();
        issues.retain(|issue| !needed.contains(issue));
        if issues.len() == before { break; }
    }
    jobs.iter().filter(|j| issues.contains(&j.issue_id.as_str())).map(|j| j.id.clone()).collect()
}

/// İş kaydı arşivi bu süpürmede koşabilir mi: state.json okundu, Docker okundu (yığın kalıntısı biliniyor) ve bu
/// oturumda YouTrack eşitlemesi başardı (güncel listede duran iş taşınmasın; liste boşsa her iş taşınabilir sanılırdı).
pub fn archive_allowed(state_ok: bool, docker_ok: bool, issues_synced: bool) -> bool { state_ok && docker_ok && issues_synced }

/// Seçilen kayıtları önce arşive yazar, ardından kalanları kaydeder; ikisi de başarılıysa listeden çıkarır.
/// Arşiv yazılamazsa kayıt yazılmaz; kayıt yazılamazsa liste değişmez (arşivde fazladan satır kalabilir, kayıp olmaz).
pub fn archive_then_remove<T: Clone>(items: &mut Vec<T>, pick: impl Fn(&T) -> bool,
    write_archive: impl FnOnce(&[T]) -> Result<(), String>, save: impl FnOnce(&[T]) -> Result<(), String>) -> Result<Vec<T>, String> {
    let (moved, kept): (Vec<T>, Vec<T>) = items.iter().cloned().partition(|item| pick(item));
    if moved.is_empty() { return Ok(moved); }
    write_archive(&moved)?;
    save(&kept)?;
    *items = kept;
    Ok(moved)
}

#[cfg(test)]
mod archive_tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use std::cell::RefCell;

    fn now() -> chrono::DateTime<chrono::Utc> { Utc.with_ymd_and_hms(2026, 11, 17, 12, 0, 0).unwrap() }

    fn cand(id: &str, issue: &str, status: &str, days_ago: i64) -> ArchiveCandidate {
        ArchiveCandidate { id: id.into(), issue_id: issue.into(), status: status.into(),
            updated_at: (now() - chrono::Duration::days(days_ago)).to_rfc3339(), busy: false, leftovers: false, wait_for: Vec::new(), listed: false }
    }

    #[test]
    fn only_old_finished_clean_issues_are_archived() {
        let mut busy = cand("6", "ABC-6", "done", 60); busy.busy = true;
        let mut left = cand("7", "ABC-7", "closed", 60); left.leftovers = true;
        let mut bad_time = cand("8", "ABC-8", "done", 60); bad_time.updated_at = "dün".into();
        let mut listed = cand("10", "ABC-10", "closed", 60); listed.listed = true;
        let jobs = vec![
            cand("1", "ABC-1", "done", 31), cand("2", "ABC-2", "closed", 45), cand("3", "ABC-3", "done", 29),
            cand("4", "ABC-4", "needs_attention", 90), cand("5a", "ABC-5", "done", 90), cand("5b", "ABC-5", "stopped", 90),
            busy, left, bad_time, cand("9a", "ABC-9", "closed", 90), cand("9b", "ABC-9", "done", 40), listed,
        ];
        assert_eq!(archivable_jobs(&jobs, now()), vec!["1".to_string(), "2".to_string(), "9a".to_string(), "9b".to_string()]);
    }

    #[test]
    fn archive_needs_state_docker_and_youtrack_sync() {
        assert!(archive_allowed(true, true, true));
        assert!(!archive_allowed(true, true, false), "YouTrack eşitlemesi başarmadan arşiv yok");
        assert!(!archive_allowed(true, false, true));
        assert!(!archive_allowed(false, true, true));
    }

    #[test]
    fn issues_still_awaited_are_not_archived() {
        let mut waiting = cand("2", "ABC-2", "queued", 1);
        waiting.wait_for = vec!["ABC-1".into()];
        // ABC-3 taşınmayan ABC-4'ün beklediği; ABC-4 de ABC-5'i bekliyor ama ABC-4 taşınmıyor, ABC-5 kalır.
        let mut four = cand("4", "ABC-4", "done", 5);
        four.wait_for = vec!["ABC-5".into()];
        let mut six = cand("6", "ABC-6", "done", 90);
        six.wait_for = vec!["ABC-7".into()];
        let jobs = vec![cand("1", "ABC-1", "done", 90), waiting, four, cand("5", "ABC-5", "done", 90), six, cand("7", "ABC-7", "done", 90)];
        // ABC-6 ve ABC-7 birlikte taşınır (bekleyen de taşınıyor).
        assert_eq!(archivable_jobs(&jobs, now()), vec!["6".to_string(), "7".to_string()]);
    }

    #[test]
    fn archive_is_written_before_state_and_failure_keeps_records() {
        let order = RefCell::new(Vec::new());
        let mut items = vec![1, 2, 3, 4];
        let moved = archive_then_remove(&mut items, |n| n % 2 == 0,
            |m| { order.borrow_mut().push(format!("arşiv {:?}", m)); Ok(()) },
            |k| { order.borrow_mut().push(format!("kayıt {:?}", k)); Ok(()) }).unwrap();
        assert_eq!(moved, vec![2, 4]);
        assert_eq!(items, vec![1, 3]);
        assert_eq!(*order.borrow(), vec!["arşiv [2, 4]".to_string(), "kayıt [1, 3]".to_string()]);
        // Arşiv yazılamazsa kayıt hiç yazılmaz, liste aynı kalır.
        let saved = RefCell::new(false);
        let mut items = vec![1, 2];
        assert!(archive_then_remove(&mut items, |_| true, |_| Err("disk dolu".into()), |_| { *saved.borrow_mut() = true; Ok(()) }).is_err());
        assert!(!*saved.borrow());
        assert_eq!(items, vec![1, 2]);
        // Kayıt yazılamazsa liste aynı kalır.
        assert!(archive_then_remove(&mut items, |_| true, |_| Ok(()), |_| Err("yazılamadı".into())).is_err());
        assert_eq!(items, vec![1, 2]);
        // Seçilen yoksa ikisi de çağrılmaz.
        assert!(archive_then_remove(&mut items, |_| false, |_| panic!("arşiv"), |_| panic!("kayıt")).unwrap().is_empty());
    }
}

#[cfg(test)]
mod r5_tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn root() -> PathBuf { PathBuf::from("/w/acme-app-worktrees") }

    fn job(id: &str, status: &str, mr: MrState) -> CleanupJob {
        CleanupJob {
            issue_id: id.into(), status: status.into(), worktree: format!("/w/acme-app-worktrees/{}", id),
            worktree_real: Some(root().join(id)), branch: format!("feature/{}-ozet", id), branch_exists: true,
            mr_iid: Some(1), mr, busy: false, dirty: Some(false), unpushed: Some(false), orphan: false,
        }
    }

    fn input(jobs: Vec<CleanupJob>) -> CleanupInput {
        CleanupInput {
            root: root(), repo: PathBuf::from("/w/acme-app"), state_ok: true, jobs, stacks: Vec::new(), dirs: Vec::new(), prefix: "slipway".into(),
            check_files: Vec::new(), npm_cache: Vec::new(), npm_active_keys: Vec::new(),
            app_checks_dir: PathBuf::from("/d/slipway/checks"), app_checks: Vec::new(), bench_enabled: false,
            now: Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap(), only_issue: None,
        }
    }

    fn stack(project: &str, hours_ago: i64) -> StackInfo {
        StackInfo { project: project.into(), newest: Some(Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap() - chrono::Duration::hours(hours_ago)) }
    }

    #[test]
    fn merged_clean_job_is_fully_removed() {
        let mut i = input(vec![job("ABC-823", "done", MrState::Merged)]);
        i.stacks = vec![stack("slipway-abc-823", 1), stack("slipway-abc-823-claude", 1), stack("slipway-abc-82", 1)];
        i.check_files = vec![root().join(".slipway-checks/review/ABC-823-r1.patch"), root().join(".slipway-checks/visual/ABC-823"),
            root().join(".slipway-checks/visual/ABC-8230"), root().join(".slipway-checks/logs/deps-ABC-823"),
            root().join(".slipway-checks/logs/deps-ABC-8230"), root().join(".slipway-checks/logs/ABC-823"), root().join(".slipway-checks/locks/ABC-823")];
        let plan = cleanup_plan(&i);
        assert_eq!(plan.worktrees, vec![WorktreeRemoval { issue_id: "ABC-823".into(), path: Some(root().join("ABC-823")),
            branch: Some("feature/ABC-823-ozet".into()), save: LeftoverSave::Nothing }]);
        // Kendi iki yığını hemen iner (yaş aranmaz); slipway-abc-82 başka işin adı değil ve 6 saatten yeni.
        assert_eq!(plan.stacks, vec!["slipway-abc-823".to_string(), "slipway-abc-823-claude".to_string()]);
        // Yalnız review/visual/runs altındaki ve logs/deps-<iş> biçimindeki, adı tam bu işe ait girdiler
        // (ABC-8230, deps- öneksiz logs girdisi ve locks/ değil).
        assert_eq!(plan.check_files, vec![root().join(".slipway-checks/review/ABC-823-r1.patch"), root().join(".slipway-checks/visual/ABC-823"),
            root().join(".slipway-checks/logs/deps-ABC-823")]);
    }

    #[test]
    fn open_mr_is_never_touched() {
        for status in ["done", "closed"] {
            let mut i = input(vec![job("ABC-805", status, MrState::Open)]);
            i.stacks = vec![stack("slipway-abc-805", 48), stack("slipway-abc-805-claude", 48)];
            i.check_files = vec![root().join(".slipway-checks/review/ABC-805-r1.patch")];
            let plan = cleanup_plan(&i);
            assert!(plan.worktrees.is_empty() && plan.stacks.is_empty() && plan.check_files.is_empty(), "{status}");
            assert!(plan.kept.iter().any(|k| k.contains("ABC-805") && k.contains("MR açık")));
        }
    }

    #[test]
    fn active_or_waiting_job_is_never_touched() {
        let mut statuses: Vec<&str> = ACTIVE_STATUSES.to_vec();
        statuses.extend(["needs_attention", "awaiting_approval", "stopped", "failed", "error", "waiting_limit", "base_broken", "split_proposed", "mr_open"]);
        for status in statuses {
            let mut i = input(vec![job("ABC-815", status, MrState::Merged)]);
            i.stacks = vec![stack("slipway-abc-815", 48)];
            let plan = cleanup_plan(&i);
            assert!(plan.worktrees.is_empty() && plan.stacks.is_empty(), "{status}");
        }
        // Kayıt bitmiş görünse de Slipway o an iş için adım koşuyorsa dokunulmaz.
        let mut busy = job("ABC-815", "done", MrState::Merged);
        busy.busy = true;
        let mut i = input(vec![busy]);
        i.stacks = vec![stack("slipway-abc-815-claude", 48)];
        let plan = cleanup_plan(&i);
        assert!(plan.worktrees.is_empty() && plan.stacks.is_empty());
        // Aynı işin ikinci kaydı etkinse ilki bitmiş olsa da dokunulmaz.
        let plan = cleanup_plan(&input(vec![job("ABC-815", "done", MrState::Merged), job("ABC-815", "fixing", MrState::Merged)]));
        assert!(plan.worktrees.is_empty());
    }

    #[test]
    fn unreadable_state_or_mr_blocks_removal() {
        let mut i = input(vec![job("ABC-1", "done", MrState::Merged)]);
        i.state_ok = false;
        i.stacks = vec![stack("slipway-zz-1", 48)];
        i.dirs = vec![LeftoverDir { path: root().join(".bench-old"), modified: Some(i.now - chrono::Duration::days(30)) }];
        assert_eq!(cleanup_plan(&i).worktrees.len() + cleanup_plan(&i).stacks.len() + cleanup_plan(&i).dirs.len(), 0);
        let plan = cleanup_plan(&input(vec![job("ABC-1", "done", MrState::Unknown)]));
        assert!(plan.worktrees.is_empty() && plan.kept[0].contains("okunamadı"));
        let mut no_mr = job("ABC-2", "closed", MrState::Unknown);
        no_mr.mr_iid = None;
        assert!(cleanup_plan(&input(vec![no_mr])).worktrees.is_empty());
        assert_eq!(MrState::from_gitlab(Some("locked")), MrState::Open);
        assert_eq!(MrState::from_gitlab(Some("garip")), MrState::Unknown);
        assert_eq!(MrState::from_gitlab(None), MrState::Unknown);
    }

    #[test]
    fn dirty_or_unpushed_work_needs_patch_or_is_kept() {
        for (dirty, unpushed) in [(Some(true), Some(false)), (Some(false), Some(true)), (None, Some(false)), (Some(false), None)] {
            let mut merged = job("ABC-3", "done", MrState::Merged);
            merged.dirty = dirty; merged.unpushed = unpushed;
            let plan = cleanup_plan(&input(vec![merged]));
            assert_eq!(plan.worktrees[0].save, LeftoverSave::Patch, "birleşmiş: {dirty:?} {unpushed:?}");
            let mut closed = job("ABC-3", "closed", MrState::Closed);
            closed.dirty = dirty; closed.unpushed = unpushed;
            let plan = cleanup_plan(&input(vec![closed]));
            assert!(plan.worktrees.is_empty(), "kapalı: {dirty:?} {unpushed:?}");
        }
        let plan = cleanup_plan(&input(vec![job("ABC-3", "closed", MrState::Closed)]));
        assert_eq!(plan.worktrees[0].save, LeftoverSave::Nothing);
    }

    fn orphan(id: &str, status: &str, mr: MrState) -> CleanupJob {
        // Git kaydı kayıp: kirlilik ve push durumu okunamaz.
        CleanupJob { orphan: true, dirty: None, unpushed: None, ..job(id, status, mr) }
    }

    #[test]
    fn orphan_worktree_merged_is_archived_then_removed() {
        let plan = cleanup_plan(&input(vec![orphan("ABC-9", "done", MrState::Merged)]));
        assert_eq!(plan.worktrees, vec![WorktreeRemoval { issue_id: "ABC-9".into(), path: Some(root().join("ABC-9")),
            branch: None, save: LeftoverSave::Archive }]);
        assert!(plan.orphans_kept.is_empty());
    }

    #[test]
    fn orphan_worktree_closed_is_archived_then_removed() {
        let plan = cleanup_plan(&input(vec![orphan("ABC-9", "closed", MrState::Closed)]));
        assert_eq!(plan.worktrees, vec![WorktreeRemoval { issue_id: "ABC-9".into(), path: Some(root().join("ABC-9")),
            branch: None, save: LeftoverSave::Archive }]);
        // Kökün dışındaki yetim klasör yine silinmez.
        let mut outside = orphan("ABC-9", "closed", MrState::Closed);
        outside.worktree_real = Some(PathBuf::from("/w/elsewhere/ABC-9"));
        assert!(cleanup_plan(&input(vec![outside])).worktrees.is_empty());
        // Klasör yoksa yetimlik sayılmaz: olağan kural (kapalı ve okunamadı: dokunulmaz).
        let mut gone = orphan("ABC-9", "closed", MrState::Closed);
        gone.worktree_real = None;
        assert!(cleanup_plan(&input(vec![gone])).worktrees.is_empty());
    }

    #[test]
    fn orphan_worktree_with_open_or_unknown_mr_is_kept_and_warned() {
        for (status, mr) in [("done", MrState::Open), ("done", MrState::Unknown), ("fixing", MrState::Merged)] {
            let plan = cleanup_plan(&input(vec![orphan("ABC-9", status, mr)]));
            assert!(plan.worktrees.is_empty(), "{status} {mr:?}");
            assert_eq!(plan.orphans_kept, vec!["ABC-9".to_string()], "{status} {mr:?}");
        }
        let now = Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap();
        assert!(orphan_warning_due(None, now));
        assert!(!orphan_warning_due(Some(now - chrono::Duration::hours(23)), now));
        assert!(orphan_warning_due(Some(now - chrono::Duration::hours(24)), now));
    }

    #[test]
    fn gitdir_file_is_parsed() {
        let wt = root().join("ABC-9");
        assert_eq!(gitdir_target(&wt, "gitdir: /w/acme-app/.git/worktrees/ABC-9\n"), Some(PathBuf::from("/w/acme-app/.git/worktrees/ABC-9")));
        assert_eq!(gitdir_target(&wt, "gitdir: ../x/.git"), Some(wt.join("../x/.git")));
        assert_eq!(gitdir_target(&wt, "gitdir:   "), None);
        assert_eq!(gitdir_target(&wt, "[core]\n"), None);
    }

    #[test]
    fn paths_outside_root_are_never_removed() {
        let bad = [
            "/w/acme-app-worktrees/../acme-app", "/w/acme-app-worktrees/ABC-4/..", "/w/acme-app-worktrees/./ABC-4",
            "/w/acme-app-worktrees/sub/ABC-4", "/w/elsewhere/ABC-4", "/w/acme-app-worktrees", "acme-app-worktrees/ABC-4",
            "/w/acme-app-worktrees/ABC-44", "/",
        ];
        for path in bad {
            let mut j = job("ABC-4", "done", MrState::Merged);
            j.worktree_real = Some(PathBuf::from(path));
            let plan = cleanup_plan(&input(vec![j]));
            assert!(plan.worktrees.is_empty(), "{path}");
            assert!(!is_job_worktree_path(&root(), Path::new("/w/acme-app"), Path::new(path), "ABC-4"), "{path}");
        }
        assert!(is_job_worktree_path(&root(), Path::new("/w/acme-app"), &root().join("ABC-4"), "ABC-4"));
        // Ana klon kökün altında olsa bile silinmez.
        assert!(!is_job_worktree_path(&root(), &root().join("ABC-4"), &root().join("ABC-4"), "ABC-4"));
        // Göreli ya da ".." içeren kök hiçbir şey sildirmez.
        let mut i = input(vec![job("ABC-4", "done", MrState::Merged)]);
        i.root = PathBuf::from("/w/x/../acme-app-worktrees");
        assert!(cleanup_plan(&i).worktrees.is_empty());
        i.root = PathBuf::from("/");
        assert!(cleanup_plan(&i).worktrees.is_empty());
        // Kontrol dosyası da yalnız .slipway-checks/<review|visual|runs>/<ad> biçiminde.
        let mut i = input(vec![job("ABC-4", "done", MrState::Merged)]);
        i.check_files = vec![root().join(".slipway-checks/review/../../ABC-4"), root().join(".slipway-checks/ABC-4"), PathBuf::from("/tmp/.slipway-checks/review/ABC-4")];
        assert!(cleanup_plan(&i).check_files.is_empty());
    }

    #[test]
    fn missing_worktree_still_cleans_branch_and_stacks() {
        let mut j = job("ABC-5", "done", MrState::Merged);
        j.worktree_real = None;
        let mut i = input(vec![j.clone()]);
        i.stacks = vec![stack("slipway-abc-5-claude", 1)];
        let plan = cleanup_plan(&i);
        assert_eq!(plan.worktrees[0].path, None);
        assert_eq!(plan.worktrees[0].branch.as_deref(), Some("feature/ABC-5-ozet"));
        assert_eq!(plan.stacks, vec!["slipway-abc-5-claude".to_string()]);
        // Hiç kalıntısı yoksa ne plan ne gerekçe: MR durumu boşuna sorulmaz.
        j.branch_exists = false;
        assert!(!has_leftovers(&j, &[], &[], &root(), "slipway"));
        assert_eq!(cleanup_plan(&input(vec![j])), CleanupPlan::default());
    }

    #[test]
    fn unsafe_branch_names_are_kept() {
        assert!(deletable_branch("fix/ABC-805-kargo-ayari", "ABC-805"));
        for bad in ["master", "-D", "fix/ABC-805/../master", "fix/ABC-805 x", "fix/ABC-805@{1}", "fix/ABC-805.lock", ""] {
            assert!(!deletable_branch(bad, "ABC-805"), "{bad}");
        }
        let mut j = job("ABC-6", "done", MrState::Merged);
        j.branch = "master".into();
        assert_eq!(cleanup_plan(&input(vec![j])).worktrees[0].branch, None);
    }

    #[test]
    fn orphan_stacks_need_six_hours_and_no_owner() {
        let mut i = input(vec![job("ABC-805", "needs_attention", MrState::Open)]);
        i.stacks = vec![stack("slipway-abc-125-merge", 30), stack("slipway-zz-1", 2), stack("slipway-abc-805", 30), stack("slipway-abc-805-claude", 30),
            stack("slipway-bench", 300), stack("slipway-bench-dal", 300), stack("backend", 300), stack("other-project", 300),
            StackInfo { project: "slipway-zz-2".into(), newest: None }, stack("slipway-Kotu", 30)];
        let plan = cleanup_plan(&i);
        assert_eq!(plan.stacks, vec!["slipway-abc-125-merge".to_string()]);
        // Tek iş temizliğinde sahipsiz yığın süpürülmez.
        i.only_issue = Some("ABC-805".into());
        assert!(cleanup_plan(&i).stacks.is_empty());
    }

    #[test]
    fn generic_prefix_owns_only_slipway_names() {
        // Varsayılan profil `slipway` önekiyle çalışır; başka önekli `other-*` yığınlarına ve `.other-checks`'e dokunmaz.
        let mut i = input(vec![job("ABC-823", "done", MrState::Merged)]);
        i.prefix = "slipway".into();
        i.stacks = vec![stack("slipway-abc-823", 1), stack("other-abc-823", 1), stack("slipway-eski", 30), stack("other-eski", 30),
            stack("slipway-bench", 300)];
        i.check_files = vec![root().join(".slipway-checks/review/ABC-823-r1.patch"), root().join(".other-checks/review/ABC-823-r1.patch")];
        let plan = cleanup_plan(&i);
        assert_eq!(plan.stacks, vec!["slipway-abc-823".to_string(), "slipway-eski".to_string()]);
        assert_eq!(plan.check_files, vec![root().join(".slipway-checks/review/ABC-823-r1.patch")]);
        assert_eq!(claude_stack_project("slipway", Path::new("/w/ABC-1")).as_deref(), Some("slipway-abc-1-claude"));
        assert_eq!(checks_work_dir(Path::new("/w"), "slipway"), Path::new("/w/.slipway-checks"));
    }

    #[test]
    fn baselines_keep_newest_two_and_bench_week_old_when_bench_off() {
        let now = Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap();
        let dir = |name: &str, days: i64| LeftoverDir { path: root().join(name), modified: Some(now - chrono::Duration::days(days)) };
        let mut i = input(vec![job("ABC-1", "done", MrState::Merged)]);
        i.jobs[0].worktree_real = None; i.jobs[0].branch_exists = false;
        i.dirs = vec![dir(".baseline-a", 3), dir(".baseline-b", 0), dir(".baseline-c", 1), dir(".baseline-d", 2),
            LeftoverDir { path: root().join(".baseline-e"), modified: None }, dir(".bench-master", 20), dir(".bench-base-x", 2),
            LeftoverDir { path: PathBuf::from("/w/elsewhere/.bench-z"), modified: Some(now - chrono::Duration::days(30)) }];
        let plan = cleanup_plan(&i);
        // .baseline-e (zaman okunamadı) en yeni sayılır ve kalır; sonra b; c, d, a silinir.
        let mut dirs = plan.dirs.clone(); dirs.sort();
        assert_eq!(dirs, vec![root().join(".baseline-a"), root().join(".baseline-c"), root().join(".baseline-d"), root().join(".bench-master")]);
        i.bench_enabled = true;
        assert!(!cleanup_plan(&i).dirs.contains(&root().join(".bench-master")));
        // Akışta iş varken taban/ölçüm klasörlerine dokunulmaz.
        i.bench_enabled = false;
        i.jobs.push(job("ABC-815", "checking_local", MrState::Open));
        assert!(cleanup_plan(&i).dirs.is_empty());
    }

    fn npm_dir(name: &str, hours: i64) -> LeftoverDir {
        let now = Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap();
        LeftoverDir { path: root().join(".slipway-checks/npm-cache").join(name), modified: Some(now - chrono::Duration::hours(hours)) }
    }

    fn npm_idle_input() -> CleanupInput {
        let mut i = input(vec![job("ABC-1", "done", MrState::Merged)]);
        i.jobs[0].worktree_real = None; i.jobs[0].branch_exists = false;
        i
    }

    #[test]
    fn deps_logs_are_cleaned_with_finished_job() {
        let mut j = job("ABC-760", "done", MrState::Merged);
        j.worktree_real = None; j.branch_exists = false;
        let logs = root().join(".slipway-checks/logs");
        let files = vec![logs.join("deps-ABC-760"), logs.join("deps-ABC-7601"), logs.join("deps-"), logs.join("deps-ABC-125-merge")];
        // Yalnız logs kalıntısı da işi kalıntılı sayar (MR durumu sorulur).
        assert!(has_leftovers(&j, &[], &files, &root(), "slipway"));
        let mut i = input(vec![j]);
        i.check_files = files;
        assert_eq!(cleanup_plan(&i).check_files, vec![logs.join("deps-ABC-760")]);
        // İş etkinse logs girdisi kalır.
        i.jobs[0].status = "checking_local".into();
        assert!(cleanup_plan(&i).check_files.is_empty());
    }

    fn app_entry(name: &str, is_dir: bool, hours: i64) -> AppCheckEntry {
        let now = Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap();
        AppCheckEntry { path: PathBuf::from("/d/slipway/checks").join(name), is_dir, modified: Some(now - chrono::Duration::hours(hours)) }
    }

    #[test]
    fn app_checks_keep_newest_two_runs_of_finished_job() {
        let entries = vec![
            app_entry("ABC-264-20261026-073043.json", false, 90), app_entry("ABC-264-20261026-074705", true, 80),
            app_entry("ABC-264-20261026-074705.json", false, 80), app_entry("ABC-264-20261026-074705.log", false, 80),
            app_entry("ABC-264-20261026-134448", true, 10), app_entry("ABC-264-20261026-134448-2", true, 9),
            app_entry("ABC-264-20261026-113034", true, 20), app_entry("ABC-264-kalinti.patch", false, 500),
            app_entry("ABC-264-kalinti.tar.gz", false, 500), app_entry("ABC-264-bench-20261026-080519.log", false, 500),
            app_entry("ABC-2640-20261001-000000", true, 900), app_entry("ABC-264-2026102-0735", true, 900),
        ];
        let mut plan = app_checks_job_prune(Path::new("/d/slipway/checks"), &entries, "ABC-264");
        plan.sort();
        let d = Path::new("/d/slipway/checks");
        // En yeni iki koşu: 134448-2 ve 134448. Yama, arşiv, ölçüm günlüğü, başka iş ve biçim dışı ad kalır.
        assert_eq!(plan, vec![d.join("ABC-264-20261026-073043.json"), d.join("ABC-264-20261026-074705"), d.join("ABC-264-20261026-074705.json"),
            d.join("ABC-264-20261026-074705.log"), d.join("ABC-264-20261026-113034")]);
        // Planda: bitmiş işte seçilir, etkin işte hiç seçilmez.
        let mut i = input(vec![job("ABC-264", "done", MrState::Merged)]);
        i.jobs[0].worktree_real = None; i.jobs[0].branch_exists = false;
        i.app_checks = entries.clone();
        // Yalnız beş eski koşu girdisi; bitmiş işin ölçüm günlüğü süpürmede de kalır (ölçüm kanıtı).
        let mut all = cleanup_plan(&i).app_checks;
        all.sort();
        assert_eq!(all, plan);
        i.only_issue = Some("ABC-264".into());
        assert_eq!(cleanup_plan(&i).app_checks, app_checks_job_prune(d, &entries, "ABC-264"));
        i.only_issue = None;
        i.jobs[0].status = "fixing".into();
        assert!(cleanup_plan(&i).app_checks.is_empty());
        // Kök dışı ya da ".." içeren yol seçilmez.
        let bad = vec![AppCheckEntry { path: PathBuf::from("/d/slipway/checks/../ABC-264-20261001-000000"), is_dir: true, modified: None },
            AppCheckEntry { path: PathBuf::from("/d/other/ABC-264-20261001-000000"), is_dir: true, modified: None }];
        let mut many = bad.clone();
        many.extend((0..4).map(|n| app_entry(&format!("ABC-264-2026110{}-000000", n), true, 1)));
        assert!(app_checks_job_prune(d, &many, "ABC-264").iter().all(|p| p.starts_with(d) && !p.to_string_lossy().contains("..")));
        assert_eq!(check_run_key("ABC-264-20261026-134448-12.log", "ABC-264"), Some(("ABC-264-20261026-134448-12", ("20261026-134448", 12))));
        assert_eq!(check_run_key("ABC-264-20261026-134448-x", "ABC-264"), None);
    }

    #[test]
    fn bench_and_leftover_files_are_never_selected() {
        let names = ["ABC-9-bench-20261001-000000.log", "ABC-9-bench-20261001-000000.dal.log", "x.dal.log", "ABC-9-kalinti.patch",
            "ABC-9-kalinti-20261001.tar.gz", "ABC-9-20261001-000000-bench-.log"];
        let entries: Vec<AppCheckEntry> = names.iter().map(|n| app_entry(n, false, 10_000)).collect();
        let d = Path::new("/d/slipway/checks");
        for n in names { assert!(protected_check_name(n), "{n}"); }
        assert!(app_checks_stray(d, &entries, &[], &[], Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap()).is_empty());
        assert!(app_checks_stray(d, &entries, &["ABC-9"], &[], Utc.with_ymd_and_hms(2026, 11, 13, 12, 0, 0).unwrap()).is_empty());
        assert!(app_checks_job_prune(d, &entries, "ABC-9").is_empty());
        assert!(!protected_check_name("junit.unit.xml") && !protected_check_name("ABC-9-20261001-000000.log"));
    }

    #[test]
    fn app_checks_stray_files_older_than_a_day() {
        let entries = vec![
            app_entry("junit.unit.xml", false, 30), app_entry("blast_radius.txt", false, 2), app_entry("logs", true, 300),
            app_entry("ABC-9-bench-20261001-000000.log", false, 300), app_entry("ABC-9-kalinti.patch", false, 300),
            app_entry("ABC-7-20261001-000000.json", false, 300), app_entry("ABC-8-20261001-000000.json", false, 300),
            app_entry("ABC-8-bench-20261001-000000.log", false, 300),
            AppCheckEntry { path: PathBuf::from("/d/slipway/checks/eski.txt"), is_dir: false, modified: None },
        ];
        let mut i = input(vec![job("ABC-7", "done", MrState::Merged), job("ABC-8", "coding", MrState::Open)]);
        for j in i.jobs.iter_mut() { j.worktree_real = None; j.branch_exists = false; }
        i.app_checks = entries;
        let mut plan = cleanup_plan(&i).app_checks;
        plan.sort();
        // Yalnız eski junit gider; ölçüm günlüğü (kayıtsız işin de), yama, taze dosya, klasör, zamanı okunamayan, kayıtlı
        // işin koşusu (keep-2 kuralının) ve etkin işin dosyaları kalır.
        let d = Path::new("/d/slipway/checks");
        assert_eq!(plan, vec![d.join("junit.unit.xml")]);
        // Tek iş temizliğinde başıboş dosyalara bakılmaz.
        i.only_issue = Some("ABC-7".into());
        assert!(cleanup_plan(&i).app_checks.is_empty());
    }

    #[test]
    fn npm_cache_keeps_newest_two() {
        let mut i = npm_idle_input();
        i.npm_cache = vec![npm_dir("aaaaaaaaaaaaaaaa-v20", 50), npm_dir("bbbbbbbbbbbbbbbb-v20", 1), npm_dir("cccccccccccccccc-v20", 30),
            npm_dir("dddddddddddddddd-v18", 10), LeftoverDir { path: root().join(".slipway-checks/npm-cache/eeeeeeeeeeeeeeee-v20"), modified: None },
            npm_dir("baska-klasor", 500), npm_dir("ffffffffffffffff-v20.tmp", 48), npm_dir("1111111111111111-v20.tmp", 2),
            LeftoverDir { path: root().join(".slipway-checks/npm-cache/../npm-cache/9999999999999999-v20"), modified: Some(i.now - chrono::Duration::days(9)) },
            LeftoverDir { path: PathBuf::from("/tmp/npm-cache/7777777777777777-v20"), modified: Some(i.now - chrono::Duration::days(9)) }];
        let mut plan = cleanup_plan(&i).npm_cache;
        plan.sort();
        // Zamanı okunamayan (e) en yeni sayılır ve kalır, sonra b; d, c, a silinir. Biçim dışı ad, taze .tmp ve kök dışı yol kalır.
        let cache = root().join(".slipway-checks/npm-cache");
        assert_eq!(plan, vec![cache.join("aaaaaaaaaaaaaaaa-v20"), cache.join("cccccccccccccccc-v20"), cache.join("dddddddddddddddd-v18"),
            cache.join("ffffffffffffffff-v20.tmp")]);
        // Tek iş temizliğinde npm önbelleğine dokunulmaz.
        i.only_issue = Some("ABC-1".into());
        assert!(cleanup_plan(&i).npm_cache.is_empty());
    }

    #[test]
    fn npm_cache_keeps_active_job_key() {
        let mut i = npm_idle_input();
        i.npm_cache = vec![npm_dir("aaaaaaaaaaaaaaaa-v20", 50), npm_dir("bbbbbbbbbbbbbbbb-v20", 1), npm_dir("cccccccccccccccc-v20", 30)];
        i.npm_active_keys = vec!["aaaaaaaaaaaaaaaa-v20".into()];
        assert!(cleanup_plan(&i).npm_cache.is_empty());
        i.npm_active_keys = vec!["cccccccccccccccc-v20".into()];
        assert_eq!(cleanup_plan(&i).npm_cache, vec![root().join(".slipway-checks/npm-cache/aaaaaaaaaaaaaaaa-v20")]);
        assert!(npm_cache_key_valid("0123456789abcdef-v20"));
        for bad in ["0123456789abcdef", "0123456789abcde-v20", "0123456789abcdeg-v20", "0123456789abcdef-v", "0123456789abcdef-v2x", "../x-v20"] {
            assert!(!npm_cache_key_valid(bad), "{bad}");
        }
    }

    #[test]
    fn npm_cache_deleting_entries_are_finished_and_not_counted() {
        let mut i = npm_idle_input();
        // İki .del girdisi en yeni olsa da "en yeni iki"ye sayılmaz: a ve b kalır, c ile .del'ler silinir.
        i.npm_cache = vec![npm_dir("aaaaaaaaaaaaaaaa-v20", 5), npm_dir("bbbbbbbbbbbbbbbb-v20", 6), npm_dir("cccccccccccccccc-v20", 30),
            npm_dir("dddddddddddddddd-v20.del-1763380000", 0), npm_dir("eeeeeeeeeeeeeeee-v20.del-1", 1), npm_dir("ffffffffffffffff-v20.del-x", 1)];
        let mut plan = cleanup_plan(&i).npm_cache;
        plan.sort();
        let cache = root().join(".slipway-checks/npm-cache");
        assert_eq!(plan, vec![cache.join("cccccccccccccccc-v20"), cache.join("dddddddddddddddd-v20.del-1763380000"), cache.join("eeeeeeeeeeeeeeee-v20.del-1")]);
        assert_eq!(npm_cache_doomed_name("aaaaaaaaaaaaaaaa-v20", 42).as_deref(), Some("aaaaaaaaaaaaaaaa-v20.del-42"));
        assert_eq!(npm_cache_doomed_name("aaaaaaaaaaaaaaaa-v20.tmp", 42).as_deref(), Some("aaaaaaaaaaaaaaaa-v20.del-42"));
        assert_eq!(npm_cache_doomed_name("aaaaaaaaaaaaaaaa-v20.del-1", 42), None);
        assert_eq!(npm_cache_doomed_name("baska", 42), None);
        // Akışta iş varken .del de beklenir.
        i.jobs.push(job("ABC-2", "preparing", MrState::Open));
        assert!(cleanup_plan(&i).npm_cache.is_empty());
    }

    #[test]
    fn npm_cache_skipped_when_busy() {
        let mut i = npm_idle_input();
        i.npm_cache = vec![npm_dir("aaaaaaaaaaaaaaaa-v20", 50), npm_dir("bbbbbbbbbbbbbbbb-v20", 1), npm_dir("cccccccccccccccc-v20", 30),
            npm_dir("ffffffffffffffff-v20.tmp", 48)];
        let mut busy = i.clone();
        busy.jobs.push(job("ABC-2", "preparing", MrState::Open));
        let plan = cleanup_plan(&busy);
        assert!(plan.npm_cache.is_empty());
        assert!(plan.kept.iter().any(|k| k.contains("npm")));
        let mut busy = i.clone();
        busy.jobs[0].busy = true;
        assert!(cleanup_plan(&busy).npm_cache.is_empty());
        assert_eq!(cleanup_plan(&i).npm_cache.len(), 2);
    }

    #[test]
    fn single_issue_scope_and_project_names() {
        assert_eq!(compose_project("slipway", "ABC-805"), "slipway-abc-805");
        assert_eq!(compose_project("slipway", "ABC-805"), "slipway-abc-805");
        assert_eq!(parse_docker_created("2026-11-13 13:55:05 +0300 +03"), Some(Utc.with_ymd_and_hms(2026, 11, 13, 10, 55, 5).unwrap()));
        assert_eq!(parse_docker_created("dün"), None);
        let mut i = input(vec![job("ABC-7", "done", MrState::Merged), job("ABC-8", "done", MrState::Merged)]);
        i.only_issue = Some("ABC-8".into());
        let plan = cleanup_plan(&i);
        assert_eq!(plan.worktrees.iter().map(|w| w.issue_id.as_str()).collect::<Vec<_>>(), vec!["ABC-8"]);
        assert!(belongs_to("ABC-8-r1.patch", "ABC-8") && belongs_to("ABC-8", "ABC-8") && !belongs_to("ABC-80", "ABC-8"));
    }

    #[test]
    fn leftover_issue_asks_mr_of_every_record() {
        // Eski kaydın kalıntısı yok ama iş yine de seçilir: çağıran bütün kayıtların MR'ını sorar, eski kayıt Unknown kalmaz.
        let mut old = job("ABC-700", "closed", MrState::Unknown);
        old.worktree_real = None; old.branch_exists = false;
        let fresh = job("ABC-700", "done", MrState::Unknown);
        let jobs = vec![old, fresh, job("ABC-701", "done", MrState::Unknown)];
        let leftover = |j: &CleanupJob| j.worktree_real.is_some() || j.branch_exists;
        assert_eq!(issues_with_leftovers(&jobs, None, leftover), vec!["ABC-700".to_string(), "ABC-701".to_string()]);
        assert_eq!(issues_with_leftovers(&jobs, Some("ABC-701"), leftover), vec!["ABC-701".to_string()]);
        // Kaydından biri etkin ya da adım koşuyorsa MR'ı sorulmaz (plan zaten dokunmaz).
        let mut busy = job("ABC-702", "done", MrState::Unknown);
        busy.busy = true;
        let jobs = vec![job("ABC-702", "done", MrState::Unknown), busy, job("ABC-703", "done", MrState::Unknown), job("ABC-703", "fixing", MrState::Unknown)];
        assert!(issues_with_leftovers(&jobs, None, leftover).is_empty());
        // Hiçbir kaydında kalıntı yoksa sorulmaz.
        let mut bare = job("ABC-704", "done", MrState::Unknown);
        bare.worktree_real = None; bare.branch_exists = false;
        assert!(issues_with_leftovers(&[bare], None, leftover).is_empty());
    }
}

// ── Claude oturum kapanışı (R6) ───────────────────────────────────────────
// Zaman aşımında Claude kapatıldı ama başlattığı `pytest.sh` ve runner konteynerleri sahipsiz
// kaldı; yeni oturum aynı yığında üçüncü koşuyu başlattı, koşular birbirini kilitledi. Claude Code her Bash aracını
// kendi süreç grubunda açıyor (pgid = kabuğun pid'i), bu yüzden yalnız Claude'un grubunu öldürmek yetmez: koşu
// boyunca Claude'un altındaki süreçler (pid, grup, başlama zamanı) kimliğiyle kaydedilir, kapanışta yalnız bunlar ve
// bunların kurduğu gruplar öldürülür. Başlama zamanı pid yeniden kullanımını ayırır.

/// `ps -A -o pid=,ppid=,pgid=,stat=,lstart=,comm=` satırı. `comm` boş olabilir (eski biçim, okunamayan ad).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProcRow { pub pid: i32, pub ppid: i32, pub pgid: i32, pub stat: String, pub started: String, pub comm: String }

/// Sürecin kimliği: pid, grup ve başlama zamanı. Aynı pid'i alan başka süreç farklı başlama zamanıyla ayrılır.
pub type ProcId = (i32, i32, String);

pub fn proc_id(row: &ProcRow) -> ProcId { (row.pid, row.pgid, row.started.clone()) }

pub fn parse_ps_rows(text: &str) -> Vec<ProcRow> {
    text.lines().filter_map(|line| {
        let mut parts = line.split_whitespace();
        let pid = parts.next()?.parse().ok()?;
        let ppid = parts.next()?.parse().ok()?;
        let pgid = parts.next()?.parse().ok()?;
        let stat = parts.next()?.to_string();
        // lstart hep beş parça ("Fri Nov 13 12:10:01 2026"); kalanı komut adı (yolunda boşluk olabilir).
        let rest: Vec<&str> = parts.collect();
        if rest.is_empty() { return None; }
        let split = rest.len().min(5);
        Some(ProcRow { pid, ppid, pgid, stat, started: rest[..split].join(" "), comm: rest[split..].join(" ") })
    }).collect()
}

/// Kökün bu tablodaki kimliği kayıtlıysa kök ve tüm torunları; değilse boş (kök pid'i başka sürece geçmiş olabilir).
pub fn tree_ids(rows: &[ProcRow], root: i32, seen: &HashSet<ProcId>) -> HashSet<ProcId> {
    let mut out = HashSet::new();
    let Some(root_row) = rows.iter().find(|r| r.pid == root) else { return out };
    if !seen.contains(&proc_id(root_row)) { return out; }
    let mut frontier = vec![root];
    let mut pids: HashSet<i32> = HashSet::from([root]);
    out.insert(proc_id(root_row));
    while let Some(parent) = frontier.pop() {
        for row in rows.iter().filter(|r| r.ppid == parent && r.pid > 1) {
            if !pids.insert(row.pid) { continue; }
            out.insert(proc_id(row));
            frontier.push(row.pid);
        }
    }
    out
}

#[derive(Debug, Default, PartialEq)]
pub struct KillPlan { pub groups: Vec<i32>, pub pids: Vec<i32> }

impl KillPlan { pub fn is_empty(&self) -> bool { self.groups.is_empty() && self.pids.is_empty() } }

/// Paylaşılan Docker altyapısının süreci mi (Colima, Lima VM'i, VM'in ssh bağlantıları)? Claude bunları başlatmış
/// olsa bile (ör. Docker kaybında `colima start`) kapanışta öldürülmez: VM düşerse öteki işlerin yığınları ve canlı
/// `*_prod` konteynerleri de gider. Altyapıyı yalnız Slipway kurar.
pub fn is_infra_process(comm: &str) -> bool {
    let lower = comm.to_lowercase();
    let first = lower.split_whitespace().next().unwrap_or("");
    let name = first.rsplit('/').next().unwrap_or("").trim_end_matches(':');
    matches!(name, "colima" | "limactl" | "lima" | "ssh" | "socket_vmnet" | "vde_vmnet")
        || name.starts_with("qemu-")
        || ["colima", "limactl", "/_lima/", "/.lima/", "qemu-system", "socket_vmnet"].iter().any(|m| lower.contains(m))
}

/// Kapanışta kime sinyal gidecek. `seen`: koşu boyunca kök ya da kökün torunu olarak görülmüş kimlikler.
/// Kurallar: pid ya da grup 0/1 değil; Slipway'in kendisi ve grubu değil; ata zinciri Slipway'e kökten geçmeden varan
/// süreç (başka işin Claude'u, kontrol betikleri) hiç sayılmaz, böyle bir üyesi olan grup öldürülmez. Grup yalnız
/// lideri bizim süreçlerimizden biriyse (kökün grubu ya da Claude'un açtığı kabuk) öldürülür; değilse yalnız süreç.
/// Altyapı süreçleri (`is_infra_process`), torunları ve bunların bulunduğu gruplar hiç hedef olmaz. Zombi süreçler sayılmaz.
pub fn kill_plan(rows: &[ProcRow], root: i32, seen: &HashSet<ProcId>, own_pid: i32, own_pgid: i32) -> KillPlan {
    let by_pid: std::collections::HashMap<i32, &ProcRow> = rows.iter().map(|r| (r.pid, r)).collect();
    let root_known = seen.iter().any(|(pid, _, _)| *pid == root);
    // Ata zinciri kökten geçmeden Slipway'e varıyor mu (Slipway'in başka bir dalı)?
    let other_branch = |row: &ProcRow| -> bool {
        let mut current = row.pid;
        for _ in 0..256 {
            if root_known && current == root { return false; }
            if current == own_pid { return true; }
            match by_pid.get(&current) { Some(r) if r.ppid > 1 && r.ppid != current => current = r.ppid, _ => return false }
        }
        true
    };
    // Altyapı süreçleri ve torunları; bunlardan birinin bulunduğu grup da korunur.
    let mut infra: HashSet<i32> = rows.iter().filter(|r| r.pid > 1 && is_infra_process(&r.comm)).map(|r| r.pid).collect();
    let mut frontier: Vec<i32> = infra.iter().copied().collect();
    while let Some(parent) = frontier.pop() {
        for row in rows.iter().filter(|r| r.ppid == parent && r.pid > 1) {
            if infra.insert(row.pid) { frontier.push(row.pid); }
        }
    }
    let tree = tree_ids(rows, root, seen);
    let ours: Vec<&ProcRow> = rows.iter().filter(|r| {
        let id = proc_id(r);
        (tree.contains(&id) || seen.contains(&id)) && r.pid > 1 && r.pid != own_pid && r.pgid != own_pgid
            && !r.stat.starts_with('Z') && !other_branch(r) && !infra.contains(&r.pid)
    }).collect();
    let leaders: HashSet<i32> = seen.iter().chain(tree.iter()).filter(|(pid, pgid, _)| pid == pgid).map(|(pid, _, _)| *pid).collect();
    let foreign_groups: HashSet<i32> = rows.iter()
        .filter(|r| r.pid == own_pid || r.pgid == own_pgid || other_branch(r) || infra.contains(&r.pid)).map(|r| r.pgid).collect();
    let mut groups: Vec<i32> = ours.iter().map(|r| r.pgid)
        .filter(|g| *g > 1 && *g != own_pgid && *g != own_pid && leaders.contains(g) && !foreign_groups.contains(g)).collect();
    groups.sort(); groups.dedup();
    let mut pids: Vec<i32> = ours.iter().filter(|r| !groups.contains(&r.pgid)).map(|r| r.pid).collect();
    pids.sort(); pids.dedup();
    KillPlan { groups, pids }
}

/// Grup ya da süreç kimliği sinyal gönderilebilir mi: 0, 1 ve negatif (kill(0)/kill(-1) tüm gruba/herkese gider) hiç.
pub fn signal_target_ok(id: i32, own_pid: i32, own_pgid: i32) -> bool { id > 1 && id != own_pid && id != own_pgid }

/// `pytest.sh`'in bu worktree için kurduğu compose projesi: `<önek>-<worktree adı>-claude`. Ad güvenli değilse yok.
pub fn claude_stack_project(prefix: &str, worktree: &Path) -> Option<String> {
    let name = worktree.file_name()?.to_str()?;
    if name.is_empty() { return None; }
    let project = format!("{}-claude", compose_project(prefix, name));
    let head = format!("{}-", prefix);
    if project == format!("{}-claude", head) || !safe_project_name(prefix, &project) || project.trim_start_matches(head.as_str()).trim_matches('-') == "claude" { return None; }
    Some(project)
}

pub const TEST_WAIT_TIMEOUT_MARK: &str = "son araç çağrısı test beklemesiydi";

/// Son araç çağrısı test koşusu ya da arka plandaki koşunun beklenmesi mi?
pub fn is_test_wait_call(tool: &str, command: &str) -> bool {
    if matches!(tool, "BashOutput" | "TaskOutput") { return true; }
    if tool != "Bash" { return false; }
    let lower = command.to_lowercase();
    // Yalnız okuyan komut (`cat jest.config.js`, `grep pytest ...`) test beklemesi değildir.
    let first = lower.split_whitespace().next().unwrap_or("");
    if matches!(first, "cat" | "grep" | "rg" | "head" | "tail" | "sed" | "less" | "ls" | "find" | "wc" | "git") { return false; }
    ["pytest", "vitest", "jest", "npm test", "npm run test", "npm --prefix frontend test", "npm --prefix frontend run test", "check.sh", "go test", "cargo test"]
        .iter().any(|m| lower.contains(m))
}

/// Zaman aşımı test beklerken mi oldu (bir kez kendiliğinden sürdürülür)?
pub fn is_test_wait_timeout(error: &str) -> bool {
    error.contains("dakika içinde bitmedi") && error.contains(TEST_WAIT_TIMEOUT_MARK)
}

#[cfg(test)]
mod r6_tests {
    use super::*;

    fn row(pid: i32, ppid: i32, pgid: i32) -> ProcRow { ProcRow { pid, ppid, pgid, stat: "S".into(), started: format!("t{}", pid), comm: "/bin/sh".into() } }
    fn named(pid: i32, ppid: i32, pgid: i32, comm: &str) -> ProcRow { ProcRow { comm: comm.into(), ..row(pid, ppid, pgid) } }
    fn seen_of(rows: &[ProcRow]) -> HashSet<ProcId> { rows.iter().map(proc_id).collect() }

    const APP: i32 = 500;
    const ROOT: i32 = 1000;

    /// Slipway (500, grup 500); kontrol betiği Slipway'in grubunda; başka işin Claude'u 2000 ve kabuğu.
    fn base() -> Vec<ProcRow> {
        vec![row(1, 0, 1), row(APP, 1, APP), row(600, APP, APP), row(2000, APP, 2000), row(2001, 2000, 2001), row(2002, 2001, 2001)]
    }

    #[test]
    fn parses_ps_output() {
        let rows = parse_ps_rows("  501     1   501 Ss   Fri Nov 13 12:10:01 2026 /opt/homebrew/bin/limactl\n 7 6 7 Z+ Thu Nov 12 1:02:03 2026\nbozuk satır\n\
            9 1 9 S Fri Nov 13 12:10:01 2026 /Applications/Foo Bar.app/Contents/MacOS/foo\n");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], ProcRow { pid: 501, ppid: 1, pgid: 501, stat: "Ss".into(), started: "Fri Nov 13 12:10:01 2026".into(), comm: "/opt/homebrew/bin/limactl".into() });
        assert_eq!(rows[1].stat, "Z+");
        assert_eq!(rows[1].comm, "", "eski biçim (adsız) satır da okunur");
        assert_eq!(rows[2].comm, "/Applications/Foo Bar.app/Contents/MacOS/foo");
    }

    #[test]
    fn kills_claude_group_and_bash_tool_groups_only() {
        let mut rows = base();
        // Claude kökü kendi grubunda; Bash aracı kabuğu (1100) kendi grubunda, altında pytest.sh ve docker istemcisi.
        rows.extend([row(ROOT, APP, ROOT), row(1001, ROOT, ROOT), row(1100, ROOT, 1100), row(1101, 1100, 1100), row(1102, 1101, 1100)]);
        let seen = seen_of(&[row(ROOT, APP, ROOT)]);
        let plan = kill_plan(&rows, ROOT, &seen, APP, APP);
        assert_eq!(plan, KillPlan { groups: vec![ROOT, 1100], pids: vec![] });
    }

    #[test]
    fn orphaned_tests_are_killed_when_seen_earlier() {
        // Önceki görüntü: kök > kabuk 1100 > pytest.sh 1101. Şimdi kök ölmüş (zombi), kabuk çıkmış, pytest.sh launchd'ye kalmış.
        let earlier = vec![row(ROOT, APP, ROOT), row(1100, ROOT, 1100), row(1101, 1100, 1100)];
        let seen = seen_of(&earlier);
        let mut rows = base();
        rows.extend([ProcRow { stat: "Z".into(), ..row(ROOT, APP, ROOT) }, row(1101, 1, 1100)]);
        let plan = kill_plan(&rows, ROOT, &seen, APP, APP);
        assert_eq!(plan, KillPlan { groups: vec![1100], pids: vec![] });
    }

    #[test]
    fn never_targets_app_other_jobs_or_reused_pids() {
        let earlier = vec![row(ROOT, APP, ROOT), row(1100, ROOT, 1100), row(2000, ROOT, 2000)];
        let seen = seen_of(&earlier);
        let mut rows = base();
        // Kök gitti; 1100 pid'i başka bir sürece geçti (başlama zamanı farklı); 2000 artık başka işin Claude'u ve
        // kimliği tesadüfen aynı olsa bile ata zinciri Slipway'e kökten geçmeden varıyor.
        rows.push(ProcRow { started: "yeni".into(), ..row(1100, 1, 1100) });
        let plan = kill_plan(&rows, ROOT, &seen, APP, APP);
        assert!(plan.is_empty(), "{:?}", plan);
        // Slipway'in kendisi ve grubu, kendi kimliği kayıtlı olsa bile hedef olmaz.
        let mut seen2 = seen_of(&[row(ROOT, APP, ROOT)]);
        seen2.extend(seen_of(&base()));
        let mut rows2 = base();
        rows2.push(row(ROOT, APP, ROOT));
        let plan = kill_plan(&rows2, ROOT, &seen2, APP, APP);
        assert_eq!(plan, KillPlan { groups: vec![ROOT], pids: vec![] });
    }

    #[test]
    fn group_with_foreign_leader_or_member_is_not_killed() {
        // Torun, lideri bizim olmayan bir gruba (900) girmiş: grup değil yalnız süreç öldürülür.
        let mut rows = base();
        rows.extend([row(900, 1, 900), row(ROOT, APP, ROOT), row(1100, ROOT, 900)]);
        let seen = seen_of(&[row(ROOT, APP, ROOT)]);
        assert_eq!(kill_plan(&rows, ROOT, &seen, APP, APP), KillPlan { groups: vec![ROOT], pids: vec![1100] });
        // Torun Slipway'in grubunda (ör. kök process_group alamadı): grup da süreç de hedef değil, Slipway korunur.
        let mut rows = base();
        rows.extend([row(ROOT, APP, APP), row(1100, ROOT, APP)]);
        let seen = seen_of(&[row(ROOT, APP, APP)]);
        assert!(kill_plan(&rows, ROOT, &seen, APP, APP).is_empty());
    }

    #[test]
    fn infra_processes_are_recognized() {
        for comm in ["/opt/homebrew/bin/colima", "/opt/homebrew/bin/limactl", "ssh: /Users/u/.colima/_lima/colima/ssh.sock [mux]",
            "/usr/bin/ssh", "/opt/homebrew/bin/qemu-system-aarch64", "/opt/socket_vmnet/bin/socket_vmnet", "colima"] {
            assert!(is_infra_process(comm), "{}", comm);
        }
        for comm in ["/bin/bash", "/usr/bin/python3", "docker", "/opt/homebrew/bin/node", "", "pytest"] {
            assert!(!is_infra_process(comm), "{}", comm);
        }
    }

    #[test]
    fn colima_started_by_claude_is_never_killed() {
        // Claude Docker kaybında `colima start` koştu: kabuk 1100 > colima 1101 (kabuğun grubunda) > limactl 1102.
        // limactl hostagent kendi grubunu kurdu (1200) ve altında VM ile ssh mux var; hepsi önceki görüntülerde kayıtlı.
        let mut rows = base();
        rows.extend([row(ROOT, APP, ROOT), row(1100, ROOT, 1100), named(1101, 1100, 1100, "/opt/homebrew/bin/colima"),
            named(1102, 1101, 1100, "/opt/homebrew/bin/limactl"), named(1200, 1102, 1200, "/opt/homebrew/bin/limactl"),
            named(1201, 1200, 1200, "/opt/homebrew/bin/qemu-system-aarch64"), named(1202, 1200, 1200, "ssh: /Users/u/.colima/_lima/colima/ssh.sock [mux]"),
            row(1300, ROOT, 1300), row(1301, 1300, 1300)]);
        let seen = seen_of(&rows[base().len()..]);
        let plan = kill_plan(&rows, ROOT, &seen, APP, APP);
        // Kök ve test kabuğu (1300) grupça; 1100 grubunda colima var, yalnız kabuğun kendisi öldürülür.
        assert_eq!(plan, KillPlan { groups: vec![ROOT, 1300], pids: vec![1100] });
        // Kök öldü, colima işini bitirip çıktı, hostagent launchd'ye kaldı: kayıtlı olsa da hedef değil.
        let mut rows = base();
        rows.extend([named(1200, 1, 1200, "/opt/homebrew/bin/limactl"), named(1201, 1200, 1200, "/opt/homebrew/bin/qemu-system-aarch64"),
            named(1202, 1, 1200, "ssh: /Users/u/.colima/_lima/colima/ssh.sock [mux]")]);
        assert!(kill_plan(&rows, ROOT, &seen, APP, APP).is_empty());
    }

    #[test]
    fn unknown_root_identity_gives_no_tree() {
        let mut rows = base();
        rows.extend([row(ROOT, APP, ROOT), row(1100, ROOT, 1100)]);
        assert!(kill_plan(&rows, ROOT, &HashSet::new(), APP, APP).is_empty(), "kök kimliği yoksa ağaç yürütülmez");
        let other = seen_of(&[ProcRow { started: "eski".into(), ..row(ROOT, APP, ROOT) }]);
        assert!(tree_ids(&rows, ROOT, &other).is_empty(), "pid'i yeniden kullanan sürecin ağacı bizim değil");
    }

    #[test]
    fn signal_targets_exclude_zero_one_and_app() {
        for bad in [-5, -1, 0, 1, APP] { assert!(!signal_target_ok(bad, APP, APP), "{}", bad); }
        assert!(!signal_target_ok(700, APP, 700));
        assert!(signal_target_ok(ROOT, APP, APP));
    }

    #[test]
    fn claude_stack_project_matches_pytest_sh() {
        assert_eq!(claude_stack_project("slipway", Path::new("/w/acme-app-worktrees/ABC-805")).as_deref(), Some("slipway-abc-805-claude"));
        assert_eq!(claude_stack_project("slipway", Path::new("/w/ABC_9.x")).as_deref(), Some("slipway-abc-9-x-claude"));
        assert_eq!(claude_stack_project("slipway", Path::new("/")), None);
    }

    #[test]
    fn test_wait_timeout_is_recognized() {
        assert!(is_test_wait_call("Bash", "bash /x/slipway-checks/pytest.sh . tests/unit/foo -q"));
        assert!(is_test_wait_call("Bash", "cd frontend && npx vitest run src/a.test.ts"));
        assert!(is_test_wait_call("BashOutput", ""));
        assert!(!is_test_wait_call("Bash", "git diff --stat"));
        assert!(!is_test_wait_call("Edit", "pytest"));
        assert!(!is_test_wait_call("Bash", "cat jest.config.js"));
        assert!(!is_test_wait_call("Bash", "grep -rn pytest backend/"));
        let e = format!("Claude 90 dakika içinde bitmedi (fixing-1); {}.", TEST_WAIT_TIMEOUT_MARK);
        assert!(is_test_wait_timeout(&e));
        assert!(!is_test_wait_timeout("Claude 90 dakika içinde bitmedi (fixing-1)."));
        assert!(!is_transient_claude_error(&e), "zaman aşımı geçici hata yoluna girmez");
    }
}

// ── Arayüz açılış nöbeti ─────────────────────────────────────────────────

/// Sayfa yüklendikten sonra arayüzün `ui_ready` demesi için tanınan süre.
pub const UI_BOOT_GRACE_MS: u64 = 30_000;
/// Arayüz hiç açılmazsa en çok bu kadar kez yeniden yüklenir (bozuk paket sonsuz döngüye girmesin).
pub const UI_BOOT_MAX_RELOADS: u32 = 3;

/// Açılışta WebView sayfası hiç yüklenmediyse yeniden yüklenmeli mi. Ana iş parçacığı anahtar zinciri
/// onayını uzun süre beklerse WebKit'in içerik süreci açılamaz, tek denemelik yeniden yükleme "no current item to reload"
/// deyip boş sayfada kalabilir (beyaz ekran). Arayüz bir kez `ui_ready` dedikten sonra nöbet biter; sonraki çökmelerde
/// WebKit sayfayı kendisi yeniden yükler.
pub fn ui_boot_reload_due(ui_ready: bool, since_load_ms: u64, reloads: u32) -> bool {
    !ui_ready && reloads < UI_BOOT_MAX_RELOADS && since_load_ms >= UI_BOOT_GRACE_MS
}

#[cfg(test)]
mod ui_boot_tests {
    use super::*;

    #[test]
    fn reloads_only_when_ui_never_reported_ready() {
        assert!(!ui_boot_reload_due(false, UI_BOOT_GRACE_MS - 1, 0), "süre dolmadan yüklenmez");
        assert!(ui_boot_reload_due(false, UI_BOOT_GRACE_MS, 0));
        assert!(ui_boot_reload_due(false, 384_000, UI_BOOT_MAX_RELOADS - 1));
        assert!(!ui_boot_reload_due(false, 384_000, UI_BOOT_MAX_RELOADS), "deneme sınırı aşılmaz");
        assert!(!ui_boot_reload_due(true, 384_000, 0), "arayüz hazırsa dokunulmaz");
    }
}

// ── Açılış sırası ────────────────────────────────────────────────────────

/// Açılış temizliği (artık süreçler ve yığınlar, `reap_orphans`) bitmeden uygulama kapanınca kesilmiş iş sürdürülemez:
/// eski Claude oturumu hâlâ koşuyorsa sürdürme "Session ID ... is already in use" ile düşer. Temizlik artık
/// arka planda koştuğu için arayüz o sırada açıktır; "Yeniden dene" ve "Geri gönder" bu süre için reddedilir.
/// Diğer işler (onay, kullanım sınırı, taban beklemesi) etkilenmez.
pub fn boot_blocks_resume(boot_done: bool, stop_reason: Option<&str>) -> bool {
    !boot_done && stop_reason == Some(crate::model::stop_reason::APP_RESTART)
}

/// Uygulamanın başlattığı süreç mi (çalışma klasörüne bakmadan, `lsof` çağrısını yalnız bunlara harcamak için).
pub fn is_app_process(command: &str) -> bool {
    (command.contains("--permission-mode dontAsk") && command.contains("--allowedTools"))
        || (command.contains("exec --ignore-user-config") && command.contains("--json") && command.contains("/slipway-codex-"))
        || command.contains("/slipway-checks/")
}

/// `ps -axo pid=,command=` satırı yarım kalan işin worktree'sinde koşan bir Slipway süreci mi: Slipway'in başlattığı Claude
/// (`--permission-mode dontAsk` ve `--allowedTools`) ya da kontrol klasöründeki betikler. Kullanıcının kendi Claude oturumlarına
/// dokunulmaz. `cwd`: `lsof -Fn` çıktısı (n ile başlayan satır çalışma klasörüdür).
/// Komut satırında worktree yolu sınırlı aranır: `/w/ABC-80`, `check.sh /w/ABC-805 ...` ile eşleşmez (önek benzerliği).
/// Temizlik canlı işlerle eşzamanlı koşar; ham alt dize araması başka bir işin kontrolünü öldürebilirdi.
pub fn orphan_process_matches(command: &str, cwd_lsof: &str, worktree: &str) -> bool {
    let worktree = worktree.trim_end_matches('/');
    if worktree.is_empty() || !is_app_process(command) { return false; }
    command_mentions_path(command, worktree) || cwd_lsof.lines().any(|l| l.strip_prefix('n').is_some_and(|dir| path_inside(dir, worktree)))
}

/// `dir`, `root`un kendisi ya da altında mı (yol parçası sınırıyla).
fn path_inside(dir: &str, root: &str) -> bool {
    dir == root || dir.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

/// Komut satırında `root` yolu ya da altındaki bir yol ayrı bir parça olarak geçiyor mu. Öncesinde satır başı, boşluk,
/// tırnak ya da `=` (`--cwd=/w/ABC-1`), sonrasında satır sonu, boşluk, tırnak ya da `/` olmalı.
fn command_mentions_path(command: &str, root: &str) -> bool {
    let bytes = command.as_bytes();
    command.match_indices(root).any(|(at, _)| {
        let before_ok = at == 0 || matches!(bytes[at - 1], b' ' | b'\t' | b'"' | b'\'' | b'=');
        let end = at + root.len();
        let after_ok = end == bytes.len() || matches!(bytes[end], b'/' | b' ' | b'\t' | b'"' | b'\'');
        before_ok && after_ok
    })
}

#[cfg(test)]
mod boot_order_tests {
    use super::*;
    use crate::model::stop_reason;

    #[test]
    fn interrupted_job_waits_for_boot_cleanup() {
        assert!(boot_blocks_resume(false, Some(stop_reason::APP_RESTART)));
        assert!(!boot_blocks_resume(true, Some(stop_reason::APP_RESTART)), "temizlik bitince serbest");
        assert!(!boot_blocks_resume(false, Some(stop_reason::MR_APPROVAL)), "onay bekleyen iş beklemez");
        assert!(!boot_blocks_resume(false, None));
    }

    #[test]
    fn orphan_match_needs_app_process_inside_worktree() {
        let wt = "/w/ABC-1";
        let claude = "claude -p --permission-mode dontAsk --allowedTools Bash";
        assert!(orphan_process_matches(claude, "p12\nfcwd\nn/w/ABC-1\n", wt));
        assert!(orphan_process_matches(claude, "n/w/ABC-1/backend", wt));
        assert!(!orphan_process_matches(claude, "n/w/ABC-10", wt), "önek benzerliği eşleşmez");
        assert!(orphan_process_matches("bash /x/slipway-checks/check.sh /w/ABC-1 origin/master", "", wt));
        assert!(orphan_process_matches("bash /x/slipway-checks/check.sh /w/ABC-1/ origin/master", "", wt));
        assert!(orphan_process_matches("bash /x/slipway-checks/pytest.sh --cwd=/w/ABC-1/backend", "", wt));
        assert!(orphan_process_matches("bash /x/slipway-checks/check.sh '/w/ABC-1' origin/master", "", "/w/ABC-1/"));
        assert!(!orphan_process_matches("bash /x/slipway-checks/check.sh /w/ABC-10 origin/master", "", wt), "komutta önek benzerliği eşleşmez");
        assert!(!orphan_process_matches("bash /x/slipway-checks/check.sh /w/ABC-10/backend", "n/w/ABC-10", wt));
        assert!(!orphan_process_matches("bash /x/slipway-checks/check.sh /v/w/ABC-1 origin/master", "", wt), "başka kökteki aynı adlı klasör");
        assert!(!orphan_process_matches("claude --resume abc", "n/w/ABC-1", wt), "kullanıcının oturumu");
        assert!(!orphan_process_matches(claude, "n/w/ABC-1", ""), "worktree'siz iş hiçbir şeye dokunmaz");
        assert!(is_app_process(claude) && is_app_process("bash /x/slipway-checks/guard.sh"));
        let codex = "codex exec --ignore-user-config --sandbox workspace-write -C /w/ABC-1 --json -o /tmp/slipway-codex-uuid/last.json -";
        assert!(orphan_process_matches(codex, "", wt));
        assert!(!orphan_process_matches(codex, "", "/w/ABC-10"));
        assert!(!orphan_process_matches("codex exec -C /w/ABC-1 --json", "n/w/ABC-1", wt), "kullanıcının Codex oturumu");
        assert!(!is_app_process("claude --permission-mode dontAsk"), "allowedTools olmadan Slipway oturumu sayılmaz");
    }
}

#[cfg(test)]
mod g2_tests {
    use super::*;

    fn test(file: &str, step: &str, class: &str, related: Option<bool>) -> FailedTest {
        FailedTest { file: file.into(), name: format!("{}::t", file), step: step.into(), area: "backend".into(),
            classification: class.into(), related, ..Default::default() }
    }

    fn failing(step: &str) -> CheckStep { CheckStep { name: step.into(), ok: false, summary: "1 failed".into(), ..Default::default() } }

    #[test]
    fn each_run_gets_its_own_folder_and_out_json_lives_in_it() {
        let root = Path::new("/d/checks");
        let a = check_run_paths(root, "ABC-805", "20261113-170000", 0);
        let b = check_run_paths(root, "ABC-815", "20261113-170000", 0);
        assert_eq!(a.dir, root.join("ABC-805-20261113-170000"));
        // check.sh OUT=dirname(out.json): iki işin klasörü ayrı, Slipway'in birleşik çıktısı da koşu klasöründe.
        assert_eq!(a.out_json.parent(), Some(a.dir.as_path()));
        assert_eq!(a.log.parent(), Some(a.dir.as_path()));
        assert_ne!(a.out_json.parent(), b.out_json.parent());
        assert_eq!(check_run_paths(root, "ABC-805", "20261113-170000", 2).dir, root.join("ABC-805-20261113-170000-2"));
        // R5 kalıntı yaması (`<iş>-kalinti.patch`) ile ad çakışmaz.
        assert!(!a.dir.to_string_lossy().ends_with("kalinti.patch"));
    }

    #[test]
    fn only_large_raw_reports_are_pruned() {
        assert!(run_file_prunable("junit.unit.xml", 13_058_268));
        assert!(run_file_prunable("vitest.json", 2 * 1024 * 1024));
        assert!(!run_file_prunable("junit.idor.xml", 1756));
        assert!(!run_file_prunable("out.json", 50 * 1024 * 1024));
        assert!(!run_file_prunable("failures.md", 50 * 1024 * 1024));
        assert!(!run_file_prunable("check.log", 50 * 1024 * 1024));
    }

    #[test]
    fn check_timeout_always_fits_script_caps() {
        // Canlı ayar 75 dk: backend tek başına 2525-3582 sn, contract-drift ve taban sınıflandırması sığmıyordu.
        let live = check_limits(75);
        assert!(live.raised);
        assert_eq!(live.backend_cap_s, CHECK_BACKEND_MIN_CAP_S);
        let wide = check_limits(150);
        assert!(!wide.raised);
        assert_eq!(wide.total_s, 9000);
        assert!(wide.backend_cap_s > CHECK_BACKEND_MIN_CAP_S);
        for minutes in [0, 5, 45, 75, 105, 120, 150, 600] {
            let l = check_limits(minutes);
            assert!(l.total_s >= minutes * 60);
            assert!(l.backend_cap_s >= CHECK_BACKEND_MIN_CAP_S);
            // Backend, kilit beklemesi, contract-drift (dal + taban) ve taban sınıflandırması Slipway'in sınırına sığar.
            assert!(l.backend_cap_s + CHECK_LOCK_WAIT_S + 2 * CHECK_CONTRACT_DRIFT_CAP_S + CHECK_BASELINE_TOTAL_S < l.total_s, "{}", minutes);
        }
        let env = check_limit_env(&live);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(get("SLIPWAY_BACKEND_CAP_S"), Some(live.backend_cap_s.to_string()));
        assert_eq!(get("SLIPWAY_CONTRACT_DRIFT_CAP_S").as_deref(), Some("600"));
        assert_eq!(get("SLIPWAY_BASELINE_TOTAL_S").as_deref(), Some("900"));
        assert!(baseline_verify_timeout_s() > CHECK_LOCK_WAIT_S + CHECK_BASELINE_TOTAL_S);
        // Ayarlar ekranındaki ipucu (main.ts, check_timeout_minutes) bu en az süreyi yazıyor.
        assert_eq!(check_limits(1).total_s, 120 * 60);
    }

    #[test]
    fn unknown_tests_are_verified_on_base_before_a_claude_round() {
        // Canlı deneme: master'da da düşen zamanlama testi, bütçe bittiği için taban koşmadı, `unknown` kaldı.
        let flaky = test("backend/tests/unit/catalog/test_price_cache.py", "backend-unit", "unknown", None);
        let summary = CheckSummary { ok: false, steps: vec![failing("backend-unit")], failed_tests: vec![flaky.clone()],
            baseline: "skipped".into(), baseline_reason: Some("taban süresi doldu".into()), ..Default::default() };
        assert_eq!(baseline_verification_targets(&summary), vec![flaky.clone()]);
        // Doğrulanmadan kalırsa yine Claude'a gider (notla); karar check_outcome'da değişmedi.
        assert!(matches!(check_outcome(&summary), CheckOutcome::Related(ref l) if l.len() == 1));
        let note = baseline_note(&summary).unwrap();
        assert!(note.contains("skipped") && note.contains("taban süresi doldu") && note.contains("1 test"), "{}", note);

        // İşe bağlı test varsa tur zaten açılır: taban beklenmez.
        let mut with_related = summary.clone();
        with_related.failed_tests.push(test("backend/tests/unit/x/test_a.py", "backend-unit", "related", Some(true)));
        assert!(baseline_verification_targets(&with_related).is_empty());
        // Kendi testi olmayan düşen adım (tsc) da turu açar.
        let mut with_tsc = summary.clone();
        with_tsc.steps.push(failing("frontend-tsc"));
        assert!(baseline_verification_targets(&with_tsc).is_empty());
        // Heuristic işe bağladıysa (`related: true`) doğrulanmamış sayılmaz.
        assert!(!is_unverified(&test("a", "backend-unit", "unknown", Some(true))));
        // Yeşil ya da altyapı hatalı özet doğrulanmaz.
        assert!(baseline_verification_targets(&CheckSummary { ok: true, ..summary.clone() }).is_empty());
        assert!(baseline_verification_targets(&CheckSummary { infra_error: true, ..summary.clone() }).is_empty());
        let mut infra = summary.clone();
        infra.steps.push(CheckStep { name: "compose-up".into(), ok: false, ..Default::default() });
        assert!(baseline_verification_targets(&infra).is_empty());

        // baseline.sh tabanda da düştüğünü gösterdi: özet yeşil, Claude turu yok.
        let mut fresh = summary.clone();
        fresh.ok = true;
        fresh.baseline = "done".into();
        fresh.baseline_reason = None;
        fresh.failed_tests[0].classification = "pre-existing".into();
        fresh.failed_tests[0].related = Some(false);
        assert_eq!(check_outcome(&fresh), CheckOutcome::Pass);
        assert!(baseline_note(&fresh).is_none());
    }

    #[test]
    fn unverified_repeat_requires_explicit_opt_in_even_with_mr_notes() {
        let config = crate::model::migrate_v1_to_v2(serde_json::from_str(r#"{"require_mr_approval":false}"#).unwrap());
        assert!(!config.flow.allow_unverified_unchanged_tree);
        assert!(!Config::default().flow.allow_unverified_unchanged_tree);
        let failed = test("backend/test_unknown.py", "backend-unit", "unknown", None);
        let summary = CheckSummary { failed_tests: vec![failed.clone()], steps: vec![failing("backend-unit")],
            ..Default::default() };
        let prev = vec![failed_test_key(&failed)];
        for changed in [false, true] {
            assert_eq!(unverified_only_repeat(config.flow.allow_unverified_unchanged_tree, &prev, &summary, changed,
                "test_unknown.py tabanda da düşüyor"), None);
        }
        assert!(unverified_only_repeat(true, &prev, &summary, false, "").is_some());
    }

    #[test]
    fn unverified_checks_stop_before_claude_and_push_including_saved_acceptance() {
        let failed = test("backend/test_unknown.py", "backend-unit", "unknown", None);
        let summary = CheckSummary { failed_tests: vec![failed.clone()], ..Default::default() };
        let message = unverified_stop_message(false, Some(&summary), &[]).unwrap();
        assert!(message.contains(&failed_test_key(&failed)) && message.contains("Claude düzeltme turu açılmadı"));
        let accepted = vec![failed_test_key(&failed)];
        assert!(unverified_stop_message(false, None, &accepted).is_some());
        assert!(unverified_stop_message(true, Some(&summary), &accepted).is_none());
        let related = CheckSummary { failed_tests: vec![test("related.py", "backend-unit", "related", Some(true))], ..Default::default() };
        assert!(unverified_stop_message(false, Some(&related), &[]).is_none());
        assert!(unverified_stop_message(false, Some(&CheckSummary { ok: true, ..summary }), &[]).is_none());
    }

    #[test]
    fn unverified_tests_pass_once_after_a_claude_round_that_left_them() {
        // G2 incelemesi: master'da da düşen zamanlama testi, taban doğrulanamadı; Claude koda dokunmadı, mr.notes'a yazdı.
        let flaky = FailedTest { name: "test_bulk_price_lookup_under_budget".into(),
            ..test("backend/tests/unit/catalog/test_price_cache.py", "backend-unit", "unknown", None) };
        let summary = CheckSummary { ok: false, steps: vec![failing("backend-unit")], failed_tests: vec![flaky.clone()],
            baseline: "skipped".into(), ..Default::default() };
        let key = failed_test_key(&flaky);
        assert_eq!(key, "backend/tests/unit/catalog/test_price_cache.py::test_bulk_price_lookup_under_budget");
        let prev = vec![key.clone()];
        // Ağaç değişmedi: not aranmaz, bir kez geçilir.
        assert_eq!(unverified_only_repeat(true, &prev, &summary, false, ""), Some(vec![key.clone()]));
        // Ağaç değişti: Claude testi notunda andıysa (işle ilgisiz) geçilir, anmadıysa yeni tur.
        assert_eq!(unverified_only_repeat(true, &prev, &summary, true, "- test_price_cache.py zamanlamaya bağlı, işle ilgisiz"), Some(vec![key.clone()]));
        assert_eq!(unverified_only_repeat(true, &prev, &summary, true, "- test_bulk_price_lookup_under_budget master'da da düşüyor"), Some(vec![key.clone()]));
        assert_eq!(unverified_only_repeat(true, &prev, &summary, true, "başka bir not"), None);
        // Kısa ad nota tesadüfen girmiş sayılmaz.
        let short = FailedTest { file: "a/t.py".into(), name: "t".into(), ..flaky.clone() };
        let short_summary = CheckSummary { failed_tests: vec![short.clone()], ..summary.clone() };
        assert_eq!(unverified_only_repeat(true, &[failed_test_key(&short)], &short_summary, true, "test notu"), None);
        // Daha önce Claude'a gitmemiş tur: geçiş yok.
        assert_eq!(unverified_only_repeat(true, &[], &summary, false, ""), None);
        // Yeni bir doğrulanamayan test eklendi: o test Claude'a hiç gitmedi.
        let other = test("backend/tests/unit/x/test_other.py", "backend-unit", "unknown", None);
        let wider = CheckSummary { failed_tests: vec![flaky.clone(), other], ..summary.clone() };
        assert_eq!(unverified_only_repeat(true, &prev, &wider, false, ""), None);
        // İşe bağlı test ya da kendi testi olmayan düşen adım varsa geçiş yok.
        let mut related = summary.clone();
        related.failed_tests.push(test("backend/tests/unit/x/test_a.py", "backend-unit", "related", Some(true)));
        assert_eq!(unverified_only_repeat(true, &prev, &related, false, ""), None);
        let mut tsc = summary.clone();
        tsc.steps.push(failing("frontend-tsc"));
        assert_eq!(unverified_only_repeat(true, &prev, &tsc, false, ""), None);
        // Altyapı hatası geçiş sayılmaz.
        assert_eq!(unverified_only_repeat(true, &prev, &CheckSummary { infra_error: true, ..summary.clone() }, false, ""), None);
        // Gönderilenlerin bir kısmı artık geçiyor: kalanlar yine gönderilenler arasında, geçilir.
        let two = vec![key.clone(), "x::y".into()];
        assert_eq!(unverified_only_repeat(true, &two, &summary, false, ""), Some(vec![key.clone()]));
        // Taban doğrulaması altyapısı: çıkış 2 ya da altyapı hatalı özet dalın sonucunu değiştirmez.
        assert!(baseline_verify_infra(2, None));
        assert!(baseline_verify_infra(1, Some(&CheckSummary { infra_error: true, ..Default::default() })));
        assert!(!baseline_verify_infra(1, Some(&summary)));
        assert!(!baseline_verify_infra(0, None));
        let note = unverified_pass_note(&[key.clone()]);
        let notes = with_unverified_note("- Benchmark gerekmedi", Some(&note));
        assert_eq!(notes, format!("- Benchmark gerekmedi\n- {}", note));
        // Aynı not iki kez yazılmaz; geçiş kalkınca satır da kalkar.
        assert_eq!(with_unverified_note(&notes, Some(&note)), notes);
        assert_eq!(with_unverified_note(&notes, None), "- Benchmark gerekmedi");
        assert_eq!(with_unverified_note("", Some("x")), "- x");
        assert!(note.contains("test_price_cache.py") && note.contains("Push'tan önce bakın") && !note.contains('\u{2014}'), "{}", note);
    }

    #[test]
    fn baseline_field_is_optional_and_missing_means_unknown() {
        // Eski check.sh özeti: alan yok. `unknown` test varsa sınıflandırma "bilinmiyor" sayılır.
        let old: CheckSummary = serde_json::from_str(r#"{"ok":false,"failed_tests":[{"file":"a","name":"t","step":"backend-unit","classification":"unknown","related":null}]}"#).unwrap();
        assert_eq!(old.baseline, "");
        assert!(old.baseline_reason.is_none());
        assert!(baseline_incomplete(&old));
        assert!(baseline_note(&old).unwrap().contains("bilinmiyor"));
        let clean: CheckSummary = serde_json::from_str(r#"{"ok":true}"#).unwrap();
        assert!(baseline_note(&clean).is_none());
        // Yeni özet (K adımı parse_results.py): `baseline` ve `baseline_reason`.
        let new: CheckSummary = serde_json::from_str(r#"{"ok":false,"baseline":"partial","baseline_reason":"backend taban koşusu rapor üretmedi","failed_tests":[]}"#).unwrap();
        assert!(baseline_incomplete(&new));
        assert!(baseline_note(&new).unwrap().contains("partial (backend taban koşusu rapor üretmedi)"));
        let done: CheckSummary = serde_json::from_str(r#"{"ok":true,"baseline":"done","baseline_reason":null}"#).unwrap();
        assert!(!baseline_incomplete(&done));
    }
}

// ── Kök ve ev dizini taraması ─────────────────────────────────────────────
// Bir alt ajan `find / -type d -name slowapi ...` koştu; macOS Slipway adına Müzik, Fotoğraflar,
// Ağ Birimleri, Masaüstü, İndirilenler izin pencereleri açtı. Claude Code Bash kuralı tüm komut metnine uyar, `*` her
// metni (boşluk dahil) karşılar, sondaki ` *` çıplak komutu da kapsar; yasak kuralı `&&`, `||`, `;`, `|`, `&` ile
// zincirlenmiş komutun her parçasına uygulanır (code.claude.com/docs/en/permissions). Göreli yollar (`find .`, `find src`)
// ve worktree'nin mutlak yolu engellenmez: yalnız tam kök/ev hedefi ya da izin isteyen alt klasör hedefi yakalanır.
// `bash_rule_matches`/`denied_by` belgedeki eşleşmeyi taklit eder; yalnız kalıpları sınamak için (eşleşmeyi CLI yapar).

/// Taramada kullanılan komut başları (`ls` ve `grep` yalnız özyinelemeli biçimde).
const SCAN_PROGRAMS: &[&str] = &["find", "du", "tree", "rg", "ls -*R*", "grep -*r*", "grep -*R*"];

/// Tam eşleşmesi gereken hedefler: kök ve ev dizininin kendisi.
const SCAN_ROOTS: &[&str] = &["/", "~", "~/", "$HOME", "$HOME/", "\"$HOME\"", "/Users", "/Users/"];

/// Altı da yasak hedefler: macOS'ta erişimi izin penceresi açan klasörler.
const SCAN_PROTECTED: &[&str] = &["/Volumes", "~/Library", "~/Desktop", "~/Downloads", "~/Music", "~/Pictures", "~/Movies"];

/// Ev dizini altındaki izinli klasörler (mutlak ev yoluyla da üretilir).
const HOME_PROTECTED: &[&str] = &["Library", "Desktop", "Downloads", "Music", "Pictures", "Movies"];

/// Claude'a `--disallowedTools` ile verilecek kök/ev taraması yasakları. `home` mutlak ev yolu (boşsa yalnız `~`/`$HOME`).
pub fn broad_scan_denies(home: &str) -> Vec<String> {
    let home = home.trim().trim_end_matches('/');
    let mut exact: Vec<String> = SCAN_ROOTS.iter().map(|t| t.to_string()).collect();
    let mut prefix: Vec<String> = SCAN_PROTECTED.iter().map(|t| t.to_string()).collect();
    if home.len() > 1 && home.starts_with('/') {
        exact.extend([home.to_string(), format!("{}/", home)]);
        prefix.extend(HOME_PROTECTED.iter().map(|d| format!("{}/{}", home, d)));
    }
    let mut rules = vec!["Bash(mdfind:*)".to_string(), "Bash(locate:*)".to_string()];
    for program in SCAN_PROGRAMS {
        for target in &exact {
            // `find / ...`, `du -sh ~`, `find -L / ...`. Çıplak biçim ayrıca: sondaki ` *` yalnız kuraldaki tek jokerse
            // çıplak komutu kapsar, `ls -*R* / *` `ls -R /`'u kapsamaz.
            rules.extend([format!("Bash({} {})", program, target), format!("Bash({} {} *)", program, target),
                format!("Bash({} * {})", program, target), format!("Bash({} * {} *)", program, target)]);
        }
        for target in &prefix {
            rules.extend([format!("Bash({} {}*)", program, target), format!("Bash({} * {}*)", program, target)]);
        }
    }
    rules
}

#[cfg(test)]
fn wildcard_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t, mut star, mut mark) = (0usize, 0usize, None::<usize>, 0usize);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' { star = Some(p); mark = t; p += 1; }
        else if p < pattern.len() && pattern[p] == text[t] { p += 1; t += 1; }
        else if let Some(s) = star { p = s + 1; mark += 1; t = mark; }
        else { return false; }
    }
    pattern[p..].iter().all(|c| *c == b'*')
}

#[cfg(test)]
/// Belgedeki Bash kuralı anlamı: `*` her metni karşılar, `:*` sonek ` *` ile aynıdır, kuraldaki tek joker sondaki
/// ` *` ise çıplak komut da eşleşir. Bash dışı kural için false.
pub fn bash_rule_matches(rule: &str, command: &str) -> bool {
    let Some(body) = rule.strip_prefix("Bash(").and_then(|r| r.strip_suffix(')')) else { return false };
    let body = body.strip_suffix(":*").map(|p| format!("{} *", p)).unwrap_or_else(|| body.to_string());
    let command = command.trim();
    if wildcard_match(body.as_bytes(), command.as_bytes()) { return true; }
    body.matches('*').count() == 1 && body.strip_suffix(" *") == Some(command)
}

#[cfg(test)]
/// Zincirlenmiş komutu (`&&`, `||`, `;`, `|`, `&`, satır sonu) parçalarına ayırıp her parçayı yasak kurallarla sınar;
/// baştaki `AD=değer` atamaları atlanır. İlk eşleşen kuralı döner.
pub fn denied_by<'a>(command: &str, rules: &'a [String]) -> Option<&'a str> {
    command.split(|c| matches!(c, ';' | '|' | '&' | '\n'))
        .map(|part| {
            let mut rest = part.trim();
            while let Some((head, tail)) = rest.split_once(' ') {
                if head.contains('=') && !head.starts_with('-') && !head.starts_with('=') { rest = tail.trim_start(); } else { break; }
            }
            rest
        })
        .filter(|part| !part.is_empty())
        .find_map(|part| rules.iter().find(|r| bash_rule_matches(r, part)).map(|r| r.as_str()))
}

#[cfg(test)]
mod broad_scan_tests {
    use super::*;

    const HOME: &str = "/Users/alice";

    #[test]
    fn rule_semantics_follow_the_docs() {
        assert!(bash_rule_matches("Bash(git push:*)", "git push origin main"));
        assert!(bash_rule_matches("Bash(git push:*)", "git push"));
        assert!(bash_rule_matches("Bash(ls *)", "ls"));
        assert!(!bash_rule_matches("Bash(ls *)", "lsof"));
        assert!(!bash_rule_matches("Bash(* --help *)", "npm --help"));
        assert!(bash_rule_matches("Bash(npm * ci)", "npm --prefix frontend ci"));
        assert!(!bash_rule_matches("Read", "ls"));
    }

    #[test]
    fn root_and_home_scans_are_denied_even_when_chained() {
        let rules = broad_scan_denies(HOME);
        for cmd in [
            "find / -type d -name slowapi -path \"*site-packages*\"",
            "find /", "find ~ -name '*.py'", "find ~/ -maxdepth 3", "find $HOME -name x", "find \"$HOME\" -name x",
            "find /Users -name x", "find /Users/alice -type d", "find -L / -name x", "find /Volumes/ag -name x",
            "find ~/Desktop -name x", "find /Users/alice/Downloads -name x",
            "du -sh ~", "du -sh /", "du -sh /Users/alice/", "ls -R /", "ls -laR ~", "tree ~", "rg slowapi /", "grep -rn slowapi ~",
            "mdfind slowapi", "locate site-packages",
            "cd backend && find / -name x", "true; find ~ -name x", "echo a | find / -name x", "X=1 find / -name x",
        ] {
            assert!(denied_by(cmd, &rules).is_some(), "yasaklanmalıydı: {}", cmd);
        }
    }

    #[test]
    fn worktree_scans_stay_allowed() {
        let rules = broad_scan_denies(HOME);
        for cmd in [
            "find . -name '*.py'", "find . -path '*site-packages*' -name slowapi", "find src -type f", "find backend/app -name x",
            "find /Users/alice/Documents/slipway/worktrees/ABC-1 -name x", "find .venv -type d -name slowapi",
            "du -sh .", "du -sh node_modules", "ls -la", "ls -R src", "ls /", "tree src", "rg slowapi backend", "grep -rn foo .",
            "python -c 'import slowapi, os; print(os.path.dirname(slowapi.__file__))'", "pip show -f slowapi",
            "cd frontend && npx vitest run src/x",
        ] {
            assert_eq!(denied_by(cmd, &rules), None, "izinli kalmalıydı: {}", cmd);
        }
    }

    #[test]
    fn home_patterns_need_an_absolute_home() {
        let without = broad_scan_denies("");
        assert!(denied_by("find ~ -name x", &without).is_some());
        assert!(!without.iter().any(|r| r.contains("/Users/alice")));
        assert_eq!(broad_scan_denies("/").len(), without.len());
        assert!(broad_scan_denies("/Users/alice/").iter().any(|r| r == "Bash(find /Users/alice *)"));
    }
}

// ── İş ilerlemesi (yalnız sunum, akış kararlarını etkilemez) ───────────────

/// Normal yol. Talimatla yeniden çalışmada SyncBase ayrıca kodlama öncesinde çalışabilir.
const PROGRESS_PATH: &[&str] = &[
    "checking", "preparing", "coding", "checking_local", "benchmarking",
    "reviewing", "staging", "committing", "syncing_base", "pushing", "creating_mr", "watching_ci",
];

pub fn progress_phase_name(phase: &str) -> &str {
    match phase {
        "checking" => "Depo kontrolü", "preparing" => "Çalışma alanı hazırlanıyor",
        "syncing_base" => "Taban eşitleme", "coding" => "Kodlama", "fixing" => "Düzeltme",
        "ci_fixing" => "CI düzeltmesi", "checking_local" | "testing" => "Yerel kontroller",
        "benchmarking" => "Benchmark", "reviewing" => "İnceleme", "staging" => "Dosya seçimi",
        "committing" => "Commit", "pushing" => "Push", "creating_mr" => "MR açılıyor",
        "watching_ci" => "CI izleme", "queued" => "Sırada", "done" | "mr_open" => "Tamamlandı",
        "awaiting_approval" => "Onay bekliyor", "waiting_limit" => "Kullanım sınırı",
        "base_broken" => "Taban bekleniyor", _ => "Durdu",
    }
}

fn progress_active(status: &str) -> bool {
    ACTIVE_STATUSES.contains(&status) && !matches!(status, "queued" | "stopping")
}

fn progress_default_secs(phase: &str) -> u64 {
    let minutes = match phase {
        "syncing_base" => 2, "coding" => 45, "checking_local" | "testing" => 40,
        "fixing" | "ci_fixing" => 20, "reviewing" => 10, "watching_ci" => 25,
        "benchmarking" => 45, _ => 1,
    };
    minutes * 60
}

pub fn phase_median_secs(phase: &str, history: &[PhaseDuration]) -> u64 {
    let mut values: Vec<u64> = history.iter()
        .filter(|d| d.phase == phase && d.completed && d.duration_secs > 0)
        .map(|d| d.duration_secs).collect();
    values.sort_unstable();
    match values.len() {
        0 => progress_default_secs(phase),
        n if n % 2 == 1 => values[n / 2],
        n => values[n / 2 - 1] + (values[n / 2] - values[n / 2 - 1]) / 2,
    }
}

/// Eski metrikler kümülatif: her işin yalnız son kontrol toplamı kullanılır.
/// Yeni phase_duration satırları doğrudan örnektir; bu aşamada eski ortalamalar bırakılır.
/// Yarım/bozuk JSONL satırı sonraki geçerli satırları engellemez.
pub fn progress_history(text: &str) -> Vec<PhaseDuration> {
    let mut samples = Vec::new();
    let mut legacy = std::collections::HashMap::new();
    for row in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        if row["kind"] == "phase_duration" {
            if let Ok(sample) = serde_json::from_value::<PhaseDuration>(row["duration"].clone()) {
                if sample.completed && sample.duration_secs > 0 { samples.push(sample); }
            }
        } else if let Some(issue) = row["issue"].as_str() {
            legacy.insert(issue.to_string(), row);
        }
    }
    if !samples.iter().any(|d| d.phase == "checking_local") {
        for row in legacy.values() {
            let runs = row["checks_runs"].as_u64().unwrap_or(0);
            let secs = row["checks_min"].as_f64().unwrap_or(0.0) * 60.0;
            if runs > 0 && secs.is_finite() && secs > 0.0 {
                samples.push(PhaseDuration { phase: "checking_local".into(),
                    started_at: String::new(), finished_at: String::new(),
                    duration_secs: (secs / runs as f64).round().max(1.0) as u64, completed: true });
            }
        }
    }
    samples
}

fn phase_timeout_secs(phase: &str, config: &Config) -> Option<u64> {
    match phase {
        "coding" | "fixing" | "ci_fixing" => Some(config.agent.timeout_minutes.max(10).saturating_mul(60)),
        "checking_local" | "testing" => Some(if config.workspace.check_script.is_empty() {
            config.flow.check_timeout_minutes.saturating_mul(60)
        } else { check_limits(config.flow.check_timeout_minutes).total_s }),
        "reviewing" => Some(1200),
        "benchmarking" => Some(config.flow.bench_timeout_minutes.max(10).saturating_mul(60)),
        "watching_ci" => Some(config.flow.pipeline_wait_minutes.saturating_mul(60)),
        _ => None, // Git/ağ adımlarının tek bir aşama süre sınırı yok.
    }
}

fn progress_index(job: &Job) -> usize {
    match job.status.as_str() {
        "fixing" | "ci_fixing" => 2,
        "testing" => 3,
        // code_round içindeki talimatla yeniden çalışma eşitlemesi. Eski rapor bulunsa da kodlama sıradadır.
        "syncing_base" if job.resume_phase.as_deref() == Some("code") => 1,
        status => PROGRESS_PATH.iter().position(|p| *p == status).unwrap_or(0),
    }
}

pub fn progress_remaining_label(seconds: u64) -> String {
    format!("~{} dk kaldı", seconds.div_ceil(60).max(1))
}

/// Saf tahmin. Henüz başlamamış düzeltme turları hesaba katılmaz.
pub fn estimate_job(job: &Job, history: &[PhaseDuration], config: &Config,
    now: chrono::DateTime<chrono::Utc>) -> JobProgress {
    let mut result = JobProgress { phase_name: progress_phase_name(&job.status).into(),
        estimated_at: now.to_rfc3339(), tone: "amber".into(), ..Default::default() };
    if matches!(job.status.as_str(), "done" | "awaiting_approval" | "mr_open") {
        result.percent = 100;
        result.remaining_secs = Some(0);
        result.tone = "green".into();
        result.label = if job.status == "awaiting_approval" { "onay bekliyor" } else { "tamamlandı" }.into();
        return result;
    }
    if job.status == "queued" {
        result.tone = "blue".into();
        result.label = "sırada".into();
        return result;
    }
    if !progress_active(&job.status) {
        if let Some(frozen) = &job.frozen_progress {
            result.percent = frozen.percent;
            result.remaining_secs = frozen.remaining_secs;
        } else { result.percent = 1; }
        result.tone = if job.status == "needs_attention" { "red" } else { "amber" }.into();
        result.label = match job.status.as_str() {
            "waiting_limit" => job.retry_at.as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| format!("sınır bekliyor, kalkış {}", at.with_timezone(&chrono::Local).format("%H:%M")))
                .unwrap_or_else(|| "sınır bekliyor".into()),
            "base_broken" => "durdu, taban bekleniyor".into(),
            "closed" => "kapatıldı".into(), _ => "durdu".into(),
        };
        return result;
    }
    let phase = job.status.as_str();
    let elapsed = job.phase_started_at.as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| (now - at.with_timezone(&chrono::Utc)).num_seconds().max(0) as u64).unwrap_or(0);
    result.done_secs = job.phase_durations.iter().map(|d| d.duration_secs).fold(0u64, u64::saturating_add);
    result.phase_median_secs = phase_median_secs(phase, history);
    result.future_secs = PROGRESS_PATH.iter().skip(progress_index(job) + 1)
        .filter(|p| (**p != "benchmarking" || config.flow.bench_enabled) && (**p != "reviewing" || config.flow.max_review_rounds > 0))
        .map(|p| phase_median_secs(p, history)).fold(0u64, u64::saturating_add);
    let current = result.phase_median_secs.saturating_sub(elapsed).max(result.phase_median_secs.div_ceil(10));
    let remaining = current.saturating_add(result.future_secs);
    let done = result.done_secs.saturating_add(elapsed);
    result.percent = ((done as f64 / (done as f64 + remaining as f64) * 100.0) as u8).clamp(1, 99);
    result.remaining_secs = Some(remaining);
    result.timeout_secs = phase_timeout_secs(phase, config);
    result.label = if result.timeout_secs.is_some_and(|t| elapsed > t) {
        "süre aşıldı".into()
    } else { progress_remaining_label(remaining) };
    result.live = true;
    result.tone = "blue".into();
    result
}

/// Mutasyon yollarının hepsi aynı noktadan geçer. Günlük/mesaj güncellemesi aşama saatini sıfırlamaz.
pub fn note_phase_change(job: &mut Job, previous: &str, history: &[PhaseDuration], config: &Config,
    now: chrono::DateTime<chrono::Utc>) -> Option<PhaseDuration> {
    if job.status == previous { return None; }
    let mut sample = None;
    if progress_active(previous) {
        let next = job.status.clone();
        job.status = previous.into();
        job.frozen_progress = Some(estimate_job(job, history, config, now));
        job.status = next;
        if let Some(started) = job.phase_started_at.as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok()) {
            let duration = PhaseDuration { phase: previous.into(), started_at: started.to_rfc3339(),
                finished_at: now.to_rfc3339(), duration_secs: (now - started.with_timezone(&chrono::Utc)).num_seconds().max(0) as u64,
                completed: progress_active(&job.status) || matches!(job.status.as_str(), "done" | "awaiting_approval") };
            job.phase_durations.push(duration.clone());
            sample = Some(duration);
        }
    }
    if previous == "queued" {
        let next = std::mem::replace(&mut job.status, previous.into());
        job.frozen_progress = Some(estimate_job(job, history, config, now));
        job.status = next;
    }
    job.phase_started_at = Some(now.to_rfc3339());
    sample
}

/// Tek yerel slot vardır; CI izlemesi slotu bırakır. Gerçek FIFO sırası önceliklidir.
/// Bağımlı işlerin MR birleşme zamanı bilinmediği için onlara kesin başlangıç verilmez.
pub fn estimate_jobs(jobs: &mut [Job], queue: &[String], active: &HashSet<String>, history: &[PhaseDuration],
    config: &Config, now: chrono::DateTime<chrono::Utc>) {
    for job in jobs.iter_mut() {
        let mut progress = estimate_job(job, history, config, now);
        progress.slot_active = active.contains(&job.id);
        job.progress = Some(progress);
    }
    let mut wait = jobs.iter().filter(|j| active.contains(&j.id))
        .filter_map(|j| j.progress.as_ref()).filter_map(|p| p.remaining_secs)
        .map(|s| s.saturating_sub(phase_median_secs("watching_ci", history))).max().unwrap_or(0);
    let mut order: Vec<String> = queue.to_vec();
    for job in jobs.iter().filter(|j| j.status == "queued" && !active.contains(&j.id) && j.wait_for.is_empty()) {
        if !order.contains(&job.id) { order.push(job.id.clone()); }
    }
    let mut position = 0;
    for id in order {
        let Some(job) = jobs.iter_mut().find(|j| j.id == id && j.status == "queued" && j.wait_for.is_empty()) else { continue };
        position += 1;
        let resume = job.resume_phase.as_deref().and_then(Phase::parse).unwrap_or(Phase::Prepare);
        let slot_wait = if phase_needs_slot(resume) { wait } else { 0 };
        let start = now + chrono::Duration::seconds(slot_wait.min(365 * 24 * 3600) as i64);
        let mut progress = job.progress.take().unwrap_or_default();
        progress.queue_position = Some(position);
        progress.estimated_start_at = Some(start.to_rfc3339());
        progress.label = format!("sırada {} · tahmini başlangıç {}", position, start.with_timezone(&chrono::Local).format("%H:%M"));
        // Sürdürülen işler hazırlıktan başlamayabilir.
        let phase = match resume {
            Phase::Prepare => "checking", Phase::Code => "fixing", Phase::LocalChecks => "checking_local",
            Phase::Bench => "benchmarking", Phase::Review => "reviewing", Phase::Stage => "staging",
            Phase::Commit => "committing", Phase::SyncBase => "syncing_base", Phase::Push => "pushing",
            Phase::CreateMr => "creating_mr", Phase::WatchCi => "watching_ci", Phase::Done => "done",
        };
        if phase_needs_slot(resume) {
            let status = std::mem::replace(&mut job.status, phase.into());
            let started = job.phase_started_at.take();
            let estimate = estimate_job(job, history, config, now);
            wait = wait.saturating_add(estimate.remaining_secs.unwrap_or(0).saturating_sub(phase_median_secs("watching_ci", history)));
            job.status = status;
            job.phase_started_at = started;
        }
        job.progress = Some(progress);
    }
    for job in jobs.iter_mut().filter(|j| j.status == "queued" && !j.wait_for.is_empty()) {
        if let Some(progress) = &mut job.progress { progress.label = "sırada · bağımlı işin birleşmesi bekleniyor".into(); }
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, TimeZone, Utc};

    fn now() -> chrono::DateTime<Utc> { Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap() }
    fn job(status: &str) -> Job {
        serde_json::from_value(serde_json::json!({
            "id":"j", "issue_id":"ABC-1", "title":"t", "branch":"b", "base_branch":"main",
            "worktree":"", "status":status, "message":"", "logs":[], "mr_url":null,
            "mr_iid":null, "ci_status":null, "session_id":"", "created_at":now().to_rfc3339(),
            "updated_at":now().to_rfc3339()
        })).unwrap()
    }
    fn sample(phase: &str, seconds: u64) -> PhaseDuration {
        PhaseDuration { phase: phase.into(), started_at: now().to_rfc3339(), finished_at: now().to_rfc3339(),
            duration_secs: seconds, completed: true }
    }
    fn config() -> Config { { let mut c = Config::default(); c.flow.bench_enabled = false; c } }

    #[test]
    fn progress_old_state_loads_and_roundtrips_timing() {
        let mut j = job("coding");
        assert!(j.phase_started_at.is_none());
        assert!(j.phase_durations.is_empty());
        assert!(j.frozen_progress.is_none());
        assert!(j.progress.is_none());
        j.phase_started_at = Some(now().to_rfc3339());
        j.phase_durations.push(sample("syncing_base", 90));
        j.frozen_progress = Some(estimate_job(&j, &[], &config(), now()));
        let decoded: Job = serde_json::from_str(&serde_json::to_string(&j).unwrap()).unwrap();
        assert_eq!(decoded.phase_started_at, j.phase_started_at);
        assert_eq!(decoded.phase_durations, j.phase_durations);
        assert_eq!(decoded.frozen_progress, j.frozen_progress);
    }

    #[test]
    fn progress_median_filters_interrupted_zero_and_other_phases() {
        let mut interrupted = sample("coding", 50_000); interrupted.completed = false;
        let mut h = vec![sample("coding", 30), sample("coding", 10), sample("coding", 0), sample("fixing", 999), interrupted];
        assert_eq!(phase_median_secs("coding", &h), 20);
        h.push(sample("coding", 100));
        assert_eq!(phase_median_secs("coding", &h), 30);
    }

    #[test]
    fn progress_defaults_and_running_floor() {
        for (phase, minutes) in [("syncing_base",2), ("coding",45), ("checking_local",40), ("fixing",20),
            ("reviewing",10), ("pushing",1), ("watching_ci",25)] {
            assert_eq!(phase_median_secs(phase, &[]), minutes * 60);
        }
        let mut j = job("watching_ci");
        j.phase_started_at = Some((now() - ChronoDuration::minutes(30)).to_rfc3339());
        let p = estimate_job(&j, &[], &config(), now());
        assert_eq!(p.remaining_secs, Some(150));
        assert_eq!(p.label, "~3 dk kaldı");
    }

    #[test]
    fn progress_active_clamps_and_done_is_100() {
        let mut j = job("watching_ci"); j.phase_started_at = Some(now().to_rfc3339());
        assert_eq!(estimate_job(&j, &[], &config(), now()).percent, 1);
        j.phase_durations.push(sample("coding", 9_000_000));
        assert_eq!(estimate_job(&j, &[], &config(), now()).percent, 99);
        j.status = "done".into();
        let p = estimate_job(&j, &[], &config(), now());
        assert_eq!(p.percent, 100); assert_eq!(p.remaining_secs, Some(0)); assert_eq!(p.tone, "green");
    }

    #[test]
    fn progress_overrun_uses_actual_phase_limits() {
        let mut c = config(); c.agent.timeout_minutes = 75;
        for (status, timeout) in [("coding",4500), ("fixing",4500), ("ci_fixing",4500), ("reviewing",1200),
            ("benchmarking",7200), ("watching_ci",5400), ("checking_local",2700)] {
            let mut j = job(status);
            j.phase_started_at = Some((now() - ChronoDuration::seconds(timeout)).to_rfc3339());
            assert_ne!(estimate_job(&j, &[], &c, now()).label, "süre aşıldı");
            assert_eq!(estimate_job(&j, &[], &c, now() + ChronoDuration::seconds(1)).label, "süre aşıldı");
        }
        c.workspace.check_script = "check.sh".into(); c.flow.check_timeout_minutes = 75;
        assert_eq!(phase_timeout_secs("checking_local", &c), Some(7200));
        assert_eq!(phase_timeout_secs("syncing_base", &c), None);
    }

    #[test]
    fn progress_phase_changes_record_only_once_and_freeze_stops() {
        let mut j = job("coding"); j.phase_started_at = Some((now() - ChronoDuration::minutes(10)).to_rfc3339());
        assert!(note_phase_change(&mut j, "coding", &[], &config(), now()).is_none());
        assert_eq!(j.phase_started_at, Some((now() - ChronoDuration::minutes(10)).to_rfc3339()));
        let before = estimate_job(&j, &[], &config(), now());
        j.status = "needs_attention".into();
        let interrupted = note_phase_change(&mut j, "coding", &[], &config(), now()).unwrap();
        assert_eq!(interrupted.duration_secs, 600); assert!(!interrupted.completed);
        let after = estimate_job(&j, &[sample("coding", 9000)], &config(), now() + ChronoDuration::days(2));
        assert_eq!(after.percent, before.percent); assert_eq!(after.remaining_secs, before.remaining_secs);
        assert_eq!(after.label, "durdu"); assert_eq!(after.tone, "red"); assert!(!after.live);
        j.status = "fixing".into(); note_phase_change(&mut j, "needs_attention", &[], &config(), now());
        j.status = "checking_local".into();
        let complete = note_phase_change(&mut j, "fixing", &[], &config(), now() + ChronoDuration::minutes(2)).unwrap();
        assert!(complete.completed); assert_eq!(complete.duration_secs, 120);
    }

    #[test]
    fn progress_nonactive_labels_and_limit_reset() {
        for status in ["stopped", "stopping", "closed", "base_broken", "waiting_limit", "awaiting_approval"] {
            let mut j = job(status); j.retry_at = Some(now().to_rfc3339());
            let p = estimate_job(&j, &[], &config(), now());
            assert!(!p.live);
            if status == "awaiting_approval" { assert_eq!(p.percent,100); assert_eq!(p.tone,"green"); }
            else { assert_eq!(p.tone,"amber"); }
            if status == "waiting_limit" {
                assert_eq!(p.label, format!("sınır bekliyor, kalkış {}", now().with_timezone(&chrono::Local).format("%H:%M")));
            }
        }
    }

    #[test]
    fn progress_history_uses_latest_legacy_record_and_exact_samples() {
        let old = "{\"issue\":\"ABC-1\",\"checks_runs\":1,\"checks_min\":90}\ninvalid\n{\"issue\":\"ABC-1\",\"checks_runs\":2,\"checks_min\":20}\n{\"issue\":\"ABC-2\",\"checks_runs\":1,\"checks_min\":20}\n";
        let h = progress_history(old);
        assert_eq!(h.len(), 2); assert_eq!(phase_median_secs("checking_local", &h), 900);
        let new = format!("{}{}\n{{\"broken\":",old,serde_json::json!({"kind":"phase_duration","duration":sample("checking_local", 300)}));
        let h = progress_history(&new);
        assert_eq!(h.len(),1); assert_eq!(phase_median_secs("checking_local", &h), 300);
    }

    #[test]
    fn progress_queue_uses_fifo_and_excludes_concurrent_ci() {
        let mut running = job("watching_ci"); running.id = "ci".into();
        let mut local = job("coding"); local.id = "local".into(); local.phase_started_at = Some(now().to_rfc3339());
        let mut first = job("queued"); first.id = "first".into();
        let mut second = job("queued"); second.id = "second".into();
        let mut jobs = vec![running, local, second, first];
        let active = HashSet::from(["local".into()]);
        let local_work = estimate_job(&jobs[1], &[], &config(), now()).remaining_secs.unwrap() - 1500;
        estimate_jobs(&mut jobs, &["first".into(), "second".into()], &active, &[], &config(), now());
        let a = jobs[3].progress.as_ref().unwrap(); let b = jobs[2].progress.as_ref().unwrap();
        assert_eq!(a.queue_position, Some(1)); assert_eq!(b.queue_position, Some(2));
        assert_eq!(a.estimated_start_at, Some((now() + ChronoDuration::seconds(local_work as i64)).to_rfc3339()));
        assert!(b.estimated_start_at > a.estimated_start_at);
        assert!(a.label.contains("tahmini başlangıç")); assert_eq!(a.percent,0);
    }

    #[test]
    fn progress_slots_free_resume_does_not_wait_for_local_work() {
        let mut local = job("coding"); local.id = "local".into();
        let mut queued = job("queued"); queued.resume_phase = Some("watch_ci".into());
        let mut jobs = vec![local, queued];
        estimate_jobs(&mut jobs, &["j".into()], &HashSet::from(["local".into()]), &[], &config(), now());
        assert_eq!(jobs[1].progress.as_ref().unwrap().estimated_start_at, Some(now().to_rfc3339()));
    }

    #[test]
    fn progress_dependency_queue_has_no_fabricated_start() {
        let mut j = job("queued"); j.wait_for.push("ABC-2".into());
        let mut jobs = vec![j];
        estimate_jobs(&mut jobs, &["j".into()], &HashSet::new(), &[], &config(), now());
        let p = jobs[0].progress.as_ref().unwrap();
        assert!(p.estimated_start_at.is_none()); assert!(p.label.contains("birleşmesi bekleniyor"));
    }

    #[test]
    fn progress_sync_base_occurrences_and_optional_rounds() {
        let mut j = job("syncing_base");
        j.resume_phase = Some("code".into());
        let early = estimate_job(&j, &[], &config(), now()).future_secs;
        j.phase_durations.push(sample("coding", 2700));
        j.resume_phase = Some("sync_base".into());
        let late = estimate_job(&j, &[], &config(), now()).future_secs;
        assert!(early > late); assert_eq!(late, (1 + 1 + 25) * 60);
        j.status = "fixing".into();
        let fix = estimate_job(&j, &[], &config(), now());
        assert_eq!(fix.phase_median_secs, 1200);
        j.fix_round = 100; j.ci_round = 100;
        assert_eq!(estimate_job(&j, &[], &config(), now()).remaining_secs, fix.remaining_secs);
        let mut c = config(); c.flow.bench_enabled = true;
        assert_eq!(estimate_job(&j, &[], &c, now()).future_secs - fix.future_secs, 2700);
    }
}
