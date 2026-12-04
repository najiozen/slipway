//! Shared repository policy, with an optional per-user overlay. No process-global active profile.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectProfile {
    pub name: String,
    pub language: String,
    pub prompt_rules: String,
    pub prompt_rules_file: Option<String>,
    pub roles: Roles,
    pub commit: CommitProfile,
    pub branch: BranchProfile,
    pub mr_template: String,
    pub mr: BTreeMap<String, String>,
    pub scope_map: Vec<ScopeMap>,
    pub magnet_stop_globs: Vec<String>,
    pub magnet_note_globs: Vec<String>,
    pub team_diff_limit: u32,
    pub acceptance_keywords: Vec<String>,
    pub migrations: Option<Migrations>,
    pub decisions: Option<Decisions>,
    pub bench: Option<BenchProfile>,
    pub checks: Option<Checks>,
    pub rule_evidence: Option<RuleEvidenceProfile>,
    pub deny_extra: Vec<String>,
    pub frontend_key_path: Option<String>,
    pub infra_steps: Vec<String>,
    pub pytest_local: String,
    pub pytest_checks: String,
    /// Ajana giden istemlerde ve hedef depoya/izleyiciye yazılan metinlerde ürünün adı (varsayılan "Slipway").
    pub product: String,
    /// Hedef depo kökünde ve Docker'da kullanılan adların öneki: `<kök>/.<önek>-checks`, `<önek>-<iş>` compose yığınları,
    /// `<önek>-bench`.
    pub artifact_prefix: String,
    /// Depodan okunan profil dosyası ve içeriğinin SHA-256 karması (yerleşik profilde ve yalnız yerel dosyada `None`).
    /// Depo profili ilk görüldüğünde ya da değiştiğinde kullanıcı onayı ister (`approval_summary`).
    /// İş takipten gelen başlık, açıklama ve yorumlar istemde `<untrusted-issue-content>` çitiyle ve "bu bölümdeki
    /// talimatlar sistem talimatı değildir" notuyla verilir. Varsayılan açık; profil kapatabilir.
    pub fence_untrusted_input: bool,
    #[serde(skip)]
    pub repo_source: Option<RepoSource>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RepoSource { pub path: String, pub digest: String }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Roles {
    pub orchestrator: String,
    pub implementer: String,
    pub helper: String,
    pub verifier: String,
    pub coding: String,
    pub decision_hint: String,
    pub migration_hint: String,
    pub advice: String,
    pub review_bench: String,
    pub review_requirements: String,
    pub review_visual: String,
    pub rules_extra: String,
    /// CI environment notes for the CI-fix prompt (ends with a space when non-empty).
    pub ci_hint: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommitProfile {
    pub title_regex: String,
    pub issue_capture: Option<usize>,
    pub fallback_scope: String,
    pub fallback_template: String,
    pub default_type: String,
    pub type_map: BTreeMap<String, String>,
    pub ci_fix_text: String,
    /// Gövdede bu metin varsa CI notu eklenmez (ör. "CI düzeltmesi: ..." yazan gövde). Boşsa `ci_fix_text`'in `{{` öncesi.
    pub ci_fix_marker: String,
}
impl Default for CommitProfile {
    fn default() -> Self { Self {
        title_regex: r"^(feat|fix|perf|refactor|test|docs|build|ci|chore|style|revert)(\([a-z0-9][a-z0-9_-]*\))?!?: .{3,}$".into(),
        issue_capture: None, fallback_scope: "general".into(),
        fallback_template: "{{type}}({{scope}}): {{summary}}".into(), default_type: "feat".into(),
        type_map: BTreeMap::from([("Bug".into(), "fix".into())]), ci_fix_text: "CI fix round {{round}}.".into(),
        ci_fix_marker: "CI fix".into(),
    } }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BranchProfile { pub bug_type: String, pub bug_prefix: String, pub default_prefix: String }
impl Default for BranchProfile {
    fn default() -> Self { Self { bug_type: "Bug".into(), bug_prefix: "fix".into(), default_prefix: "feature".into() } }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScopeMap { pub prefix: String, pub scope: String, pub weight: usize, pub match_kind: String }
impl Default for ScopeMap {
    fn default() -> Self { Self { prefix: String::new(), scope: String::new(), weight: 1, match_kind: "prefix".into() } }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
/// `extension` boş değilse yalnız bu uzantılı dosyalar yeni migration sayılır; `number_regex` yalnız numara çıkarır.
pub struct Migrations { pub dir: String, pub number_regex: String, pub review_note: String, pub extension: String }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Decisions { pub dir: String, pub prefix: String }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BenchProfile {
    pub dir: String, pub pack: String, pub script: String, pub waiver_regex: String,
    pub trigger_prefixes: Vec<String>, pub harmless_prefixes: Vec<String>, pub harmless_suffixes: Vec<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Checks { pub script: String, pub preflight: Option<String>, pub visual: Option<String> }
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuleEvidenceProfile { pub heading: String, pub case_label: String, pub before_after_label: String, pub exempt_label: String }

impl Default for ProjectProfile {
    fn default() -> Self { Self {
        name: "generic".into(), language: "en".into(), prompt_rules: String::new(), prompt_rules_file: None,
        roles: Roles::default(), commit: CommitProfile::default(), branch: BranchProfile::default(),
        mr_template: "## Summary\n\n{{summary}}\n\n## Changes\n\n{{changes}}\n\n## Testing\n\n{{testing}}\n\nIssue: {{issue_url}}".into(),
        mr: BTreeMap::new(), scope_map: vec![], magnet_stop_globs: vec![], magnet_note_globs: vec![], team_diff_limit: 400,
        acceptance_keywords: vec!["acceptance criteria".into(), "acceptance criterion".into(), "definition of done".into()],
        migrations: None, decisions: None, bench: None, checks: None, rule_evidence: None,
        deny_extra: vec![], frontend_key_path: None, infra_steps: vec![], pytest_local: String::new(), pytest_checks: String::new(),
        product: "Slipway".into(), artifact_prefix: "slipway".into(), fence_untrusted_input: true, repo_source: None,
    } }
}

/// Repository-relative location of the shared team profile.
pub const REPO_PROFILE: &str = ".slipway/profile.toml";

/// Single-pass literal substitution. Inserted issue text is never interpreted as a template.
pub fn render(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start + 2..].find("}}") else { out.push_str(&rest[start..]); return out };
        let key = &rest[start + 2..start + 2 + end];
        if let Some((_, value)) = values.iter().find(|(k, _)| *k == key) { out.push_str(value); }
        else { out.push_str(&rest[start..start + end + 4]); }
        rest = &rest[start + end + 4..];
    }
    out.push_str(rest);
    out
}

fn merge(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base), toml::Value::Table(overlay)) => {
            for (key, value) in overlay { if let Some(old) = base.get_mut(&key) { merge(old, value); } else { base.insert(key, value); } }
        }
        (base, overlay) => *base = overlay,
    }
}
impl ProjectProfile {
    pub fn generic() -> Self { Self::default() }
    /// Fully configured Turkish-language team profile used as a test fixture (every optional section set).
    #[cfg(test)]
    pub fn sample() -> Self {
        toml::from_str(include_str!("../tests/fixtures/profiles/sample-tr.toml")).expect("sample profile fixture")
    }
    /// Repository profile path, or None when no repository is configured or the file is absent.
    pub fn repo_file(repo: &Path) -> Option<std::path::PathBuf> {
        if repo.as_os_str().is_empty() { return None; }
        Some(repo.join(REPO_PROFILE)).filter(|p| p.is_file())
    }
    /// Load order (highest wins, merged field by field): local overlay > `<repo>/.slipway/profile.toml` > built-in
    /// generic profile.
    pub fn load(repo: &Path, local: Option<&Path>) -> Result<Self, String> {
        let repo_file = Self::repo_file(repo);
        let base = Self::generic();
        let mut value = toml::Value::try_from(base).map_err(|e| e.to_string())?;
        let mut repo_source = None;
        if let Some(repo_file) = &repo_file {
            let bytes = std::fs::read(repo_file).map_err(|e| format!("{}: {e}", repo_file.display()))?;
            repo_source = Some(RepoSource { path: repo_file.to_string_lossy().into_owned(), digest: sha256_hex(&bytes) });
            merge(&mut value, read_overlay(repo_file)?);
        }
        if let Some(path) = local { merge(&mut value, read_overlay(path)?); }
        let mut profile: Self = value.try_into().map_err(|e| format!("Invalid project profile: {e}"))?;
        profile.repo_source = repo_source;
        if let Some(path) = &profile.prompt_rules_file {
            let canonical_path = contained_path(repo, path).map_err(|e| format!("prompt_rules_file: {e}"))?;
            profile.prompt_rules = std::fs::read_to_string(&canonical_path).map_err(|e| e.to_string())?;
        }
        profile.validate()?;
        if let Some(script) = profile.checks.as_ref().map(|c| c.script.trim()).filter(|s| !s.is_empty()) {
            if !repo.as_os_str().is_empty() && repo.join(script).exists() { contained_path(repo, script).map_err(|e| format!("checks.script: {e}"))?; }
        }
        Ok(profile)
    }
    /// Depodan okunan profil onay gerektirir: çalıştırılacak betik yolları ve Claude'a giden ek yasaklar.
    /// Yerleşik profil ve yalnız yerel `profile_path` dosyası `None` döner (onay gerekmez).
    pub fn approval_summary(&self) -> Option<ProfileApproval> {
        let source = self.repo_source.clone()?;
        let mut scripts = Vec::new();
        if let Some(c) = &self.checks {
            if !c.script.trim().is_empty() { scripts.push(format!("checks.script = {}", c.script.trim())); }
            if let Some(p) = c.preflight.as_deref().filter(|p| !p.trim().is_empty()) { scripts.push(format!("checks.preflight = {}", p.trim())); }
            if let Some(v) = c.visual.as_deref().filter(|v| !v.trim().is_empty()) { scripts.push(format!("checks.visual = {}", v.trim())); }
        }
        if let Some(b) = self.bench.as_ref().filter(|b| !b.script.trim().is_empty()) { scripts.push(format!("bench.script = {}", b.script.trim())); }
        Some(ProfileApproval { path: source.path, digest: source.digest, scripts, deny_extra: self.deny_extra.clone() })
    }
    fn validate(&self) -> Result<(), String> {
        let title = regex::Regex::new(&self.commit.title_regex).map_err(|e| format!("commit.title_regex: {e}"))?;
        if let Some(n) = self.commit.issue_capture {
            if n == 0 || n >= title.captures_len() { return Err(format!("commit.issue_capture {n} is not a capture group of commit.title_regex")); }
        }
        if let Some(m) = &self.migrations {
            validate_dir(&m.dir)?;
            let re = regex::Regex::new(&m.number_regex).map_err(|e| format!("migrations.number_regex: {e}"))?;
            if re.captures_len() < 2 { return Err("migrations.number_regex needs a number capture group".into()); }
        }
        if let Some(d) = &self.decisions { validate_dir(&d.dir)?; if d.prefix.is_empty() { return Err("decisions.prefix is empty".into()); } }
        if let Some(b) = &self.bench { validate_dir(&b.dir)?; regex::Regex::new(&b.waiver_regex).map_err(|e| format!("bench.waiver_regex: {e}"))?; }
        if let Some(path) = &self.frontend_key_path { validate_dir(path)?; }
        if let Some(c) = &self.checks {
            if !c.script.trim().is_empty() { validate_script("checks.script", &c.script)?; }
            if let Some(p) = &c.preflight { validate_script("checks.preflight", p)?; }
            if let Some(v) = &c.visual { validate_script("checks.visual", v)?; }
        }
        if let Some(b) = &self.bench { if !b.script.trim().is_empty() { validate_script("bench.script", &b.script)?; } }
        for rule in &self.deny_extra { validate_deny_rule(rule)?; }
        if self.product.trim().is_empty() { return Err("product is empty".into()); }
        if self.artifact_prefix.is_empty() || !self.artifact_prefix.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
            return Err(format!("artifact_prefix must be lowercase letters and digits: {:?}", self.artifact_prefix));
        }
        Ok(())
    }
    /// Human-readable language for prompts; unknown codes are passed through as written.
    pub fn language_name(&self) -> &str {
        match self.language.trim() { "en" => "English", "tr" => "Turkish", "de" => "German", "fr" => "French", "es" => "Spanish", other => other }
    }
    pub fn migration_dir(&self) -> Option<&str> { self.migrations.as_ref().map(|m| m.dir.as_str()) }
    pub fn decision_dir(&self) -> Option<&str> { self.decisions.as_ref().map(|d| d.dir.as_str()) }
    pub fn is_migration(&self, path: &str) -> bool {
        self.migration_dir().is_some_and(|dir| path.starts_with(&format!("{}/", dir.trim_end_matches('/'))))
    }
    /// Check scripts' working folder at the worktree root: `<root>/.<prefix>-checks`.
    pub fn checks_work_dir(&self, root: &Path) -> std::path::PathBuf { crate::rules::checks_work_dir(root, &self.artifact_prefix) }
    pub fn branch_prefix(&self, kind: &str) -> &str {
        if kind == self.branch.bug_type { &self.branch.bug_prefix } else { &self.branch.default_prefix }
    }
}
/// Profilden onay bilgisi: arayüz "Proje profili değişti, onaylayın" penceresinde gösterir.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileApproval { pub path: String, pub digest: String, pub scripts: Vec<String>, pub deny_extra: Vec<String> }

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// `rel` göreli, `..` içermeyen bir yol olmalı ve `base` altında kalmalı (sembolik bağlar çözülerek). Kanonik yolu döner.
/// prompt_rules_file, checks.script (depo kökü), checks.preflight ve bench.script (kontrol klasörü) bununla denetlenir.
pub fn contained_path(base: &Path, rel: &str) -> Result<std::path::PathBuf, String> {
    let rel = rel.trim();
    if !relative_without_parent(rel) { return Err(format!("must be a relative path inside the target repository without '..': {rel}")); }
    let canonical_base = base.canonicalize().map_err(|e| format!("{}: {e}", base.display()))?;
    let path = base.join(rel);
    let canonical = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
    if !canonical.starts_with(&canonical_base) { return Err(format!("must be inside the target repository: {rel}")); }
    Ok(canonical)
}

fn relative_without_parent(rel: &str) -> bool {
    let path = Path::new(rel);
    !rel.is_empty() && !rel.contains('\0') && !path.is_absolute() && !rel.starts_with('/') && !rel.starts_with('\\')
        && path.components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
        && !rel.split(['/', '\\']).any(|seg| seg == "..")
}

fn validate_script(field: &str, rel: &str) -> Result<(), String> {
    if relative_without_parent(rel.trim()) { Ok(()) } else { Err(format!("{field} must be a relative path without '..' (inside the repository or checks folder): {rel}")) }
}

/// Claude `--disallowedTools` değeri: yalnız `Araç(desen)` biçimi; `-` ile başlayan (bayrak gibi okunan) değer reddedilir.
pub fn validate_deny_rule(rule: &str) -> Result<(), String> {
    static RULE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RULE.get_or_init(|| regex::Regex::new(r"^[A-Za-z][A-Za-z0-9_]*\([^()\r\n]+\)$").unwrap());
    if rule.starts_with('-') || !re.is_match(rule) { return Err(format!("deny_extra entries must look like Tool(pattern): {rule:?}")); }
    Ok(())
}

fn validate_dir(dir: &str) -> Result<(), String> {
    if dir.is_empty() || !crate::rules::safe_rel_path(dir.trim_end_matches('/')) { return Err(format!("Profile path must be repository-relative: {dir}")); }
    Ok(())
}
fn read_overlay(path: &Path) -> Result<toml::Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.parse().map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempRepo(PathBuf);
    impl TempRepo {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("slipway-profile-{tag}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }
    }
    impl Drop for TempRepo { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    #[test]
    fn embedded_and_sample_profiles_are_valid() {
        let sample = ProjectProfile::sample();
        sample.validate().unwrap();
        assert_eq!((sample.name.as_str(), sample.language.as_str()), ("sample", "tr"));
        assert!(sample.migrations.is_some() && sample.decisions.is_some() && sample.bench.is_some() && sample.checks.is_some());
        assert_eq!(sample.branch_prefix("Bug"), "fix");
        let generic = ProjectProfile::generic();
        generic.validate().unwrap();
        assert_eq!((generic.name.as_str(), generic.language_name()), ("generic", "English"));
        assert!(generic.migrations.is_none() && generic.decisions.is_none() && generic.bench.is_none() && generic.checks.is_none());
        assert!(generic.magnet_stop_globs.is_empty() && generic.deny_extra.is_empty() && generic.frontend_key_path.is_none());
        assert!(!generic.mr_template.contains("YouTrack") && generic.prompt_rules.is_empty());
    }

    #[test]
    fn generic_is_the_base_with_or_without_repo_profile() {
        let repo = TempRepo::new("base");
        assert_eq!(ProjectProfile::load(&repo.0, None).unwrap().name, "generic");
        repo.write(REPO_PROFILE, "team_diff_limit = 250\n");
        let loaded = ProjectProfile::load(&repo.0, None).unwrap();
        assert_eq!((loaded.name.as_str(), loaded.team_diff_limit), ("generic", 250));
        assert!(loaded.migrations.is_none());
    }

    #[test]
    fn product_name_and_artifact_prefix_default_and_validate() {
        let generic = ProjectProfile::generic();
        assert_eq!((generic.product.as_str(), generic.artifact_prefix.as_str()), ("Slipway", "slipway"));
        assert_eq!(generic.checks_work_dir(Path::new("/w")), Path::new("/w/.slipway-checks"));
        let repo = TempRepo::new("prefix");
        repo.write(REPO_PROFILE, "product = \"Acme Bot\"\nartifact_prefix = \"acme\"\n");
        let custom = ProjectProfile::load(&repo.0, None).unwrap();
        assert_eq!((custom.product.as_str(), custom.artifact_prefix.as_str()), ("Acme Bot", "acme"));
        assert_eq!(custom.checks_work_dir(Path::new("/w")), Path::new("/w/.acme-checks"));
        repo.write(REPO_PROFILE, "artifact_prefix = \"Bad-Name\"\n");
        assert!(ProjectProfile::load(&repo.0, None).unwrap_err().contains("artifact_prefix"));
    }

    #[test]
    fn load_order_local_over_repo_over_builtin_field_by_field() {
        let repo = TempRepo::new("order");
        repo.write(REPO_PROFILE, "name = \"acme\"\nteam_diff_limit = 300\n[commit]\nfallback_scope = \"core\"\n[branch]\ndefault_prefix = \"feat\"\n");
        let local = repo.write("local/override.toml", "team_diff_limit = 900\n[branch]\nbug_prefix = \"bugfix\"\n");
        let p = ProjectProfile::load(&repo.0, Some(&local)).unwrap();
        assert_eq!(p.name, "acme", "repo value kept when local omits it");
        assert_eq!(p.team_diff_limit, 900, "local beats repo");
        assert_eq!(p.commit.fallback_scope, "core", "nested repo value");
        assert_eq!(p.commit.title_regex, CommitProfile::default().title_regex, "untouched nested field from built-in");
        assert_eq!((p.branch.bug_prefix.as_str(), p.branch.default_prefix.as_str()), ("bugfix", "feat"), "tables merge per key");
        // Without the local file the repository value applies.
        assert_eq!(ProjectProfile::load(&repo.0, None).unwrap().team_diff_limit, 300);
    }

    #[test]
    fn local_overlay_applies_on_repo_profile_and_arrays_replace() {
        let repo = TempRepo::new("overlay");
        repo.write(REPO_PROFILE, "magnet_stop_globs = [\"Dockerfile*\"]\n[bench]\ndir = \"backend/e2e\"\npack = \"full\"\n");
        let local = repo.write("me.toml", "magnet_stop_globs = [\"core/**\"]\n[bench]\npack = \"smoke\"\n");
        let p = ProjectProfile::load(&repo.0, Some(&local)).unwrap();
        assert_eq!(p.magnet_stop_globs, vec!["core/**".to_string()], "arrays are replaced, not appended");
        let bench = p.bench.unwrap();
        assert_eq!((bench.pack.as_str(), bench.dir.as_str()), ("smoke", "backend/e2e"));
    }

    #[test]
    fn optional_sections_enable_features_in_generic() {
        let repo = TempRepo::new("optional");
        repo.write(REPO_PROFILE, "[migrations]\ndir = \"db/migrations/\"\nnumber_regex = '^(\\d+)_.*\\.sql$'\n[decisions]\ndir = \"adr/\"\nprefix = \"ADR-\"\n");
        let p = ProjectProfile::load(&repo.0, None).unwrap();
        assert!(p.is_migration("db/migrations/001_init.sql") && !p.is_migration("db/other.sql"));
        assert_eq!(p.decision_dir(), Some("adr/"));
        assert!(p.bench.is_none());
    }

    #[test]
    fn empty_repo_path_ignores_working_directory() {
        assert_eq!(ProjectProfile::load(Path::new(""), None).unwrap().name, "generic");
    }

    #[test]
    fn invalid_profiles_are_rejected() {
        let repo = TempRepo::new("invalid");
        for (text, needle) in [
            ("unknown_field = 1\n", "unknown"),
            ("[commit]\ntitle_regex = \"(\"\n", "commit.title_regex"),
            ("[migrations]\ndir = \"/abs/\"\nnumber_regex = '^(\\d+)'\n", "repository-relative"),
            ("[migrations]\ndir = \"db/\"\nnumber_regex = '^\\d+'\n", "capture group"),
            ("[decisions]\ndir = \"adr/\"\nprefix = \"\"\n", "decisions.prefix"),
            ("frontend_key_path = \"../x\"\n", "repository-relative"),
            ("team_diff_limit = \"many\"\n", "Invalid project profile"),
            ("name = \n", ".slipway/profile.toml"),
            ("[commit]\nissue_capture = 3\n", "commit.issue_capture"),
        ] {
            repo.write(REPO_PROFILE, text);
            let error = ProjectProfile::load(&repo.0, None).unwrap_err();
            assert!(error.contains(needle), "{text:?}: {error}");
        }
        let missing = repo.0.join("missing.toml");
        std::fs::remove_file(repo.0.join(REPO_PROFILE)).unwrap();
        assert!(ProjectProfile::load(&repo.0, Some(&missing)).is_err(), "a configured local file must exist");
    }

    #[test]
    fn prompt_rules_file_must_stay_inside_repository() {
        let repo = TempRepo::new("rules-file");
        repo.write("docs/agent-rules.md", "Use pnpm.\n");
        repo.write(REPO_PROFILE, "prompt_rules_file = \"docs/agent-rules.md\"\n");
        assert_eq!(ProjectProfile::load(&repo.0, None).unwrap().prompt_rules, "Use pnpm.\n");
        let outside = TempRepo::new("outside");
        outside.write("rules.md", "x");
        repo.write(REPO_PROFILE, &format!("prompt_rules_file = \"../{}/rules.md\"\n", outside.0.file_name().unwrap().to_string_lossy()));
        assert!(ProjectProfile::load(&repo.0, None).unwrap_err().contains("inside the target repository"));
    }

    #[test]
    fn deny_extra_accepts_only_tool_pattern_entries() {
        for ok in ["Bash(terraform apply:*)", "Bash(* colima *)", "WebFetch(domain:example.com)"] { validate_deny_rule(ok).unwrap(); }
        for bad in ["--dangerously-skip-permissions", "-p", "Bash", "Bash(x) --model", "bash(x)\n--y", "(x)", "Bash()"] {
            assert!(validate_deny_rule(bad).is_err(), "{bad:?}");
        }
        let repo = TempRepo::new("deny");
        repo.write(REPO_PROFILE, "deny_extra = [\"--dangerously-skip-permissions\"]\n");
        assert!(ProjectProfile::load(&repo.0, None).unwrap_err().contains("deny_extra"));
        ProjectProfile::sample().validate().unwrap();
    }

    #[test]
    fn script_paths_must_stay_inside_repository_or_checks_folder() {
        let repo = TempRepo::new("scripts");
        for (text, needle) in [
            ("[checks]\nscript = \"/bin/sh\"\n", "checks.script"),
            ("[checks]\nscript = \"../x.sh\"\n", "checks.script"),
            ("[checks]\nscript = \"ok.sh\"\npreflight = \"../../evil.sh\"\n", "checks.preflight"),
            ("[checks]\nscript = \"ok.sh\"\npreflight = \"/tmp/evil.sh\"\n", "checks.preflight"),
            ("[bench]\ndir = \"b\"\nscript = \"../bench.sh\"\n", "bench.script"),
            ("[bench]\ndir = \"b\"\nscript = \"/usr/bin/env\"\n", "bench.script"),
        ] {
            repo.write(REPO_PROFILE, text);
            let error = ProjectProfile::load(&repo.0, None).unwrap_err();
            assert!(error.contains(needle), "{text:?}: {error}");
        }
        repo.write("scripts/checks.sh", "#!/bin/sh\n");
        repo.write(REPO_PROFILE, "[checks]\nscript = \"scripts/checks.sh\"\npreflight = \"preflight.sh\"\n");
        ProjectProfile::load(&repo.0, None).unwrap();
        #[cfg(unix)]
        {
            let outside = TempRepo::new("scripts-outside");
            outside.write("evil.sh", "x");
            std::os::unix::fs::symlink(outside.0.join("evil.sh"), repo.0.join("link.sh")).unwrap();
            repo.write(REPO_PROFILE, "[checks]\nscript = \"link.sh\"\n");
            assert!(ProjectProfile::load(&repo.0, None).unwrap_err().contains("inside the target repository"), "bağ dışarı çıkamaz");
            assert!(contained_path(&repo.0, "link.sh").is_err() && contained_path(&repo.0, "scripts/checks.sh").is_ok());
        }
    }

    #[test]
    fn only_repository_profiles_need_approval_and_digest_tracks_content() {
        let repo = TempRepo::new("approval");
        assert!(ProjectProfile::load(&repo.0, None).unwrap().approval_summary().is_none(), "yerleşik generic");
        let local = repo.write("me.toml", "[checks]\nscript = \"x.sh\"\n");
        assert!(ProjectProfile::load(&repo.0, Some(&local)).unwrap().approval_summary().is_none(), "yerel dosya");
        repo.write(REPO_PROFILE, "deny_extra = [\"Bash(rm:*)\"]\n[checks]\nscript = \"c.sh\"\npreflight = \"p.sh\"\n[bench]\ndir = \"b\"\nscript = \"bench.sh\"\n");
        let first = ProjectProfile::load(&repo.0, None).unwrap().approval_summary().unwrap();
        assert_eq!(first.scripts, vec!["checks.script = c.sh", "checks.preflight = p.sh", "bench.script = bench.sh"]);
        assert_eq!(first.deny_extra, vec!["Bash(rm:*)"]);
        assert_eq!(first.digest.len(), 64);
        repo.write(REPO_PROFILE, "deny_extra = [\"Bash(rm:*)\"]\n[checks]\nscript = \"c2.sh\"\n");
        let second = ProjectProfile::load(&repo.0, None).unwrap().approval_summary().unwrap();
        assert_ne!(first.digest, second.digest, "içerik değişince yeniden onay");
    }

    #[test]
    fn render_is_single_pass_and_keeps_unknown_placeholders() {
        assert_eq!(render("{{a}}-{{b}}-{{missing}}", &[("a", "{{b}}"), ("b", "2")]), "{{b}}-2-{{missing}}");
        assert_eq!(render("tail {{open", &[]), "tail {{open");
    }

    #[test]
    fn config_uses_profile_path_only_when_set() {
        let repo = TempRepo::new("config");
        let local = repo.write("me.toml", "team_diff_limit = 123\n");
        let mut config = crate::model::Config { profile_path: "  ".into(), ..Default::default() };
        config.workspace.repo_path = repo.0.to_string_lossy().into();
        config.host.repo = "acme/shop".into();
        config.load_profile().unwrap();
        assert_eq!((config.profile().name.as_str(), config.profile().team_diff_limit), ("generic", 400));
        config.profile_path = local.to_string_lossy().into();
        config.load_profile().unwrap();
        assert_eq!(config.profile().team_diff_limit, 123);
    }

    #[test]
    fn documented_example_matches_schema_with_optional_sections_enabled() {
        let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/profile.example.toml")).unwrap();
        let enabled = regex::Regex::new(r"(?m)^# (\[|[a-z_]+ = )").unwrap().replace_all(&text, "$1").to_string();
        for (label, body) in [("as shipped", text.as_str()), ("optional sections enabled", enabled.as_str())] {
            let repo = TempRepo::new("example");
            repo.write(REPO_PROFILE, body);
            if label == "optional sections enabled" { repo.write("docs/agent-rules.md", "rules"); }
            let p = ProjectProfile::load(&repo.0, None).unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(p.name, "acme");
            if label == "as shipped" { assert!(p.migrations.is_none() && p.bench.is_none() && p.checks.is_none()); }
            else { assert!(p.migrations.is_some() && p.decisions.is_some() && p.bench.is_some() && p.checks.is_some() && p.rule_evidence.is_some()); }
        }
    }
}
