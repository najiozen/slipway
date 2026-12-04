use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

// ── Ayar şeması (v2) ──────────────────────────────────────────────────────
//
// Sağlayıcıdan bağımsız: iş takip (`tracker`), kod barındırma (`host`) ve ajan (`agent`) ayrı tablolardır. Yeni sağlayıcı
// (Jira, GitHub) yeni bir `kind` varyantı ve gerekirse o sağlayıcıya özgü isteğe bağlı bir alt tablo ekler; ortak alanlar
// (adres, proje, durumlar) değişmez. Eski düz biçim (v1, `schema_version` yok) okunurken `migrate_v1_to_v2` ile taşınır.

pub const CONFIG_SCHEMA_VERSION: u32 = 2;

/// Ayar şeması v2. Diske her zaman bu biçimde yazılır.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigV2 {
    pub schema_version: u32,
    pub tracker: TrackerConfig,
    pub host: HostConfig,
    pub agent: AgentConfig,
    pub workspace: WorkspaceConfig,
    /// İsteğe bağlı proje profili dosyası; boşsa depodaki `.slipway/profile.toml`, o da
    /// yoksa yerleşik profil.
    pub profile_path: String,
    #[serde(skip)]
    pub project_profile: crate::profile::ProjectProfile,
    pub flow: FlowConfig,
    pub ui: UiConfig,
}

/// Kod tabanının geri kalanı bu adı kullanır; tip v2 şemasıdır.
pub type Config = ConfigV2;

/// İş takip sistemi türü.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackerKind {
    #[default]
    #[serde(rename = "youtrack")]
    YouTrack,
    /// Jira Cloud: REST v3, e-posta + API belirteci (Basic).
    #[serde(rename = "jira_cloud")]
    JiraCloud,
    /// Jira Data Center/Server: REST v2, kişisel erişim belirteci (Bearer).
    #[serde(rename = "jira_dc")]
    JiraDc,
}

/// Kod barındırma türü.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostKind {
    #[default]
    #[serde(rename = "gitlab")]
    GitLab,
    /// github.com ya da GitHub Enterprise Server (`host.url` boşsa github.com).
    #[serde(rename = "github")]
    GitHub,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackerStates {
    /// İş başlayınca alınacak durum; boşsa yazılmaz.
    pub start: String,
    /// MR birleşince işin alınacağı durum; boşsa yazılmaz.
    pub done: String,
    /// `keep_open_issues` işinin MR birleşince alınacağı durum; boşsa yazılmaz.
    pub reopen: String,
    /// İşin bittiği, Slipway'in yeniden başlatmayacağı durumlar.
    pub closed: Vec<String>,
}

impl Default for TrackerStates {
    fn default() -> Self {
        Self {
            start: "In Progress".into(),
            done: "Done".into(),
            reopen: "Open".into(),
            closed: ["Done", "In Review", "Fixed", "Resolved", "Closed", "Testing"].map(String::from).to_vec(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackerConfig {
    pub kind: TrackerKind,
    pub url: String,
    /// Jira Cloud hesap e-postası (Basic kimlik doğrulamanın kullanıcı adı); diğer türlerde boş.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub email: String,
    pub project: String,
    /// Bana atanmış işleri getiren sorgu (YouTrack sorgu dili ya da Jira JQL); boşsa türün varsayılanı.
    pub query: String,
    pub states: TrackerStates,
    pub eligible_types: Vec<String>,
    /// Parça parça teslim edilen işler (ör. birden çok MR'la tamamlanan bir iş): MR birleşince kapanış durumuna alınmaz, bunun yerine
    /// `states.reopen` durumuna birleşen MR başına bir kez geri alınır; kendiliğinden başlatılmaz, yalnız elle.
    pub keep_open_issues: Vec<String>,
    /// Kasadaki belirtecin bağlı olduğu `tür kanonik-köken` (`providers::token_binding`). Belirtecin kendisi burada
    /// değildir. Arayüzden gelen değer yok sayılır; yalnız sunucu tarafı (kayıt, açılış göçü) yazar.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub token_origin: String,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            kind: TrackerKind::YouTrack,
            url: String::new(),
            email: String::new(),
            project: String::new(),
            query: "for: me".into(),
            states: TrackerStates::default(),
            eligible_types: vec!["Bug".into(), "Feature".into(), "Task".into(), "Improvement".into()],
            keep_open_issues: Vec::new(),
            token_origin: String::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    pub kind: HostKind,
    pub url: String,
    /// Depo yolu (GitLab'da `grup/proje`, GitHub'da `sahip/depo`).
    pub repo: String,
    /// Sağlayıcının kullanıcı kimlikleri; GitLab'da sayısal, GitHub'da kullanıcı adı olabilir.
    pub reviewers: Vec<String>,
    pub assignees: Vec<String>,
    pub squash: bool,
    pub delete_source_branch: bool,
    /// `TrackerConfig::token_origin` gibi: kasadaki kod barındırma belirtecinin bağlı olduğu tür ve köken.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub token_origin: String,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            kind: HostKind::GitLab,
            url: String::new(),
            repo: String::new(),
            reviewers: Vec::new(),
            assignees: Vec::new(),
            squash: true,
            delete_source_branch: true,
            token_origin: String::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeSettings {
    pub path: String,
    pub model: String,
    /// Salt okunur koşular (tamlık incelemesi, öneri) için model; boşsa `model`.
    pub review_model: String,
    pub max_budget_usd: f64,
    /// Kodlama koşusunda yönetici düzeni: ana oturum (`orchestrator_model`) kod yazmaz, işi alt ajanlara böler ve denetler.
    pub orchestrate: bool,
    pub orchestrator_model: String,
    /// Çok dosyalı uygulama, gerçek hata ayıklama.
    pub implementer_model: String,
    /// Dar düzenleme, okuma/özet ile test ve diff doğrulaması.
    pub helper_model: String,
    /// Claude Code oturum klasörü (`CLAUDE_CONFIG_DIR`); boşsa varsayılan `~/.claude`. Slipway'in hangi Claude
    /// hesabıyla çalışacağını seçer (ör. ikinci bir hesap için `~/.claude-alt`).
    pub config_dir: String,
}

impl Default for ClaudeSettings {
    fn default() -> Self {
        Self {
            path: "claude".into(),
            model: String::new(),
            review_model: String::new(),
            max_budget_usd: 0.0,
            orchestrate: false,
            orchestrator_model: "claude-fable-5-2".into(),
            implementer_model: "claude-opus-5-5".into(),
            helper_model: "claude-sonnet-5-5".into(),
            config_dir: String::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexSettings {
    pub path: String,
    pub model: String,
    pub review_model: String,
    pub effort: String,
    pub sandbox: String,
}

impl Default for CodexSettings {
    fn default() -> Self {
        Self {
            path: "codex".into(),
            model: "gpt-6.1-sol".into(),
            review_model: "gpt-6-astra".into(),
            effort: "high".into(),
            sandbox: "workspace-write".into(),
        }
    }
}

/// Gemini CLI (`gemini`). Model boşsa CLI varsayılanı; süre 0 ise ajan süre sınırı.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct GeminiSettings {
    pub path: String,
    pub model: String,
    pub extra_args: Vec<String>,
    pub timeout_minutes: u64,
    /// Belgelenmiş `--sandbox` bayrağı (macOS'ta Seatbelt `sandbox-exec`, diğerlerinde Docker/Podman). Varsayılan açık:
    /// Slipway Gemini'yi `--approval-mode yolo` ile koşar; kum havuzu olmadan kabuk komutları ana makinede onaysız çalışır.
    pub sandbox: bool,
}

impl Default for GeminiSettings {
    fn default() -> Self { Self { path: "gemini".into(), model: String::new(), extra_args: Vec::new(), timeout_minutes: 0, sandbox: true } }
}

/// opencode (`opencode run`). Model `sağlayıcı/model` biçiminde; ajan boşsa opencode varsayılanı (build).
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct OpencodeSettings {
    pub path: String,
    pub model: String,
    pub agent: String,
    pub extra_args: Vec<String>,
    pub timeout_minutes: u64,
}

impl Default for OpencodeSettings {
    fn default() -> Self { Self { path: "opencode".into(), model: String::new(), agent: String::new(), extra_args: Vec::new(), timeout_minutes: 0 } }
}

/// Ajan başına ayarlar. Yeni ajan yeni bir alt tablo ekler.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentBackends {
    pub claude: ClaudeSettings,
    pub codex: CodexSettings,
    pub gemini: GeminiSettings,
    pub opencode: OpencodeSettings,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Seçili ajan (`claude` | `codex` | `gemini` | `opencode`).
    pub backend: String,
    /// Seçili ajan kullanım sınırına takılınca sırayla denenecek ajanlar; sınır kalkana dek aşamalar yedekle sürer.
    pub fallback: Vec<String>,
    /// Ajan koşusunun süre sınırı (her ajan için).
    pub timeout_minutes: u64,
    /// Kodlama koşusunun tur sınırı (Claude uygular).
    pub max_turns: u32,
    pub backends: AgentBackends,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self { backend: "claude".into(), fallback: vec!["claude".into()], timeout_minutes: 90, max_turns: 120, backends: AgentBackends::default() }
    }
}

impl AgentConfig {
    /// Yedek zincirinde bu ajan var mı (seçili ajanın kendisi sayılmaz).
    pub fn falls_back_to(&self, backend: &str) -> bool {
        self.fallback.iter().any(|b| b.trim() == backend) && self.backend != backend
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    pub repo_path: String,
    pub workspace_root: String,
    pub base_branch: String,
    pub author_name: String,
    pub author_email: String,
    pub node_bin_dir: String,
    /// Kontrol betiği; boşsa profildeki betik.
    pub check_script: String,
    /// Kontrol betiği yoksa yedek test komutu.
    pub test_command: String,
    pub visual_env_file: String,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            repo_path: String::new(),
            workspace_root: String::new(),
            base_branch: "master".into(),
            author_name: String::new(),
            author_email: String::new(),
            node_bin_dir: String::new(),
            check_script: String::new(),
            test_command: String::new(),
            visual_env_file: String::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FlowConfig {
    pub auto_start: bool,
    pub poll_seconds: u64,
    pub max_fix_rounds: u32,
    pub max_review_rounds: u32,
    pub max_ci_rounds: u32,
    pub max_diff_lines: u32,
    pub large_diff_stops: bool,
    pub magnet_stop_globs: Vec<String>,
    pub require_mr_approval: bool,
    /// Doğrulanamayan testleri ajan turundan sonra aynı ağaçta geçmiş sayma istisnası; varsayılan kapalı.
    pub allow_unverified_unchanged_tree: bool,
    pub pipeline_wait_minutes: u64,
    pub check_timeout_minutes: u64,
    /// Benchmark önce/sonra ölçümü: her işte taban ve dal kodu ölçülür, sonuç işe yorum olarak yazılır.
    pub bench_enabled: bool,
    /// `benchmark run --pack` değeri.
    pub bench_pack: String,
    pub bench_timeout_minutes: u64,
    /// Uygulama kapanınca kesilen işler açılışta kendiliğinden sürer (`--retry` gerekmeden).
    pub auto_resume: bool,
    /// En az bir iş akıştayken bilgisayarın boşta uyumasını engelle (`platform::SleepGuard`). Uyku ajan oturumunu ve
    /// pipeline izlemesini kesiyordu.
    pub keep_awake: bool,
    /// İlk kodlama turunda iş açıkça bu kadar diff satırını aşacaksa ajan kod yazmadan bölme önerir; 0 kapalı.
    pub split_guard_lines: u32,
    /// Onay kapısı açıkken koşulları sağlayan iş push ve MR onayı beklemeden sürer (`rules::auto_approve_decision`).
    pub auto_approve: bool,
    /// Onay kapısı kapalıyken mıknatıs dosyadaki küçük ve MR notunda gerekçeli değişiklik işi durdurmaz.
    pub magnet_small_ok: bool,
    /// `magnet_small_ok` için mıknatıs dosyalardaki toplam değişiklik sınırı (eklenen + silinen satır).
    pub magnet_small_lines: u32,
    /// Kontrol betiğine `SLIPWAY_CONTRACT_DRIFT=1` verilir: router/şema değişince CI'daki `contract-drift` adımı yerelde
    /// de koşar. Onay azaltmaz, kontrol ekler; varsayılan açık.
    pub contract_drift_check: bool,
    /// Kalıntı temizliği kendiliğinden: MR'ı birleşen ya da kapanan işin worktree'si, dalı, Docker yığınları ve kontrol
    /// dosyaları silinir; açılışta ve günde bir süpürme (`rules::cleanup_plan`). Varsayılan açık.
    pub cleanup_enabled: bool,
    /// Düşen pipeline yalnız altyapı kaynaklı düşüşte (`rules::ci_failure_is_infra`) ve yalnız düşen job'lar yeniden
    /// koşturulur; `script_failure` doğrudan taban denetimine ve CI düzeltme turuna gider. Kapalıysa eski davranış: her
    /// ilk kırılmada bütün pipeline yeniden. Runner kuyruğunu boşa doldurmamak için varsayılan açık.
    pub ci_retry_infra_only: bool,
    /// MR açıkken taban dal yalnız MR çakışınca (ya da pipeline yeşil değilken) dala birleştirilir; yeşil ve çakışmasız
    /// MR'a "taban ilerledi" diye birleşim commit'i push edilmez (`rules::base_merge_needed`). İlk push öncesi eşitleme
    /// ve `--rework` eşitlemesi değişmez. Varsayılan açık.
    pub base_sync_on_conflict_only: bool,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            auto_start: false,
            poll_seconds: 120,
            max_fix_rounds: 3,
            max_review_rounds: 2,
            max_ci_rounds: 3,
            max_diff_lines: 400,
            large_diff_stops: false,
            magnet_stop_globs: Vec::new(),
            require_mr_approval: true,
            allow_unverified_unchanged_tree: false,
            pipeline_wait_minutes: 90,
            check_timeout_minutes: 45,
            bench_enabled: true,
            bench_pack: String::new(),
            bench_timeout_minutes: 120,
            auto_resume: true,
            keep_awake: true,
            split_guard_lines: 1500,
            auto_approve: false,
            magnet_small_ok: false,
            magnet_small_lines: 10,
            contract_drift_check: true,
            cleanup_enabled: true,
            ci_retry_infra_only: true,
            base_sync_on_conflict_only: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Kullanıcının seçtiği arayüz dili (`tr` ya da `en`); boşsa arayüz sistem dilini kullanır (`tr` değilse `en`).
    pub locale: String,
}

impl Default for UiConfig {
    fn default() -> Self { Self { locale: String::new() } }
}

impl Default for ConfigV2 {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            tracker: TrackerConfig::default(),
            host: HostConfig::default(),
            agent: AgentConfig::default(),
            workspace: WorkspaceConfig::default(),
            profile_path: String::new(),
            project_profile: crate::profile::ProjectProfile::generic(),
            flow: FlowConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

#[cfg(test)]
pub fn default_magnet_stop_globs() -> Vec<String> { crate::profile::ProjectProfile::generic().magnet_stop_globs }

// ── v1 → v2 göçü ─────────────────────────────────────────────────────────

/// Eski düz alan → v2 JSON göstergesi. Özel dönüşümlü alanlar (`reviewer_ids`, `assignee_ids`, `codex_fallback_claude`,
/// `profile_path`) da burada; dönüşümleri `migrate_v1_to_v2` içinde. Göç testi her v1 alanının burada olduğunu denetler.
pub const V1_FIELD_MAP: &[(&str, &str)] = &[
    ("youtrack_url", "/tracker/url"),
    ("youtrack_project", "/tracker/project"),
    ("youtrack_start_state", "/tracker/states/start"),
    ("youtrack_done_state", "/tracker/states/done"),
    ("youtrack_reopen_state", "/tracker/states/reopen"),
    ("eligible_types", "/tracker/eligible_types"),
    ("keep_open_issues", "/tracker/keep_open_issues"),
    ("gitlab_url", "/host/url"),
    ("gitlab_project", "/host/repo"),
    ("reviewer_ids", "/host/reviewers"),
    ("assignee_ids", "/host/assignees"),
    ("squash", "/host/squash"),
    ("remove_source_branch", "/host/delete_source_branch"),
    ("agent_backend", "/agent/backend"),
    ("codex_fallback_claude", "/agent/fallback"),
    ("claude_timeout_minutes", "/agent/timeout_minutes"),
    ("claude_max_turns", "/agent/max_turns"),
    ("claude_path", "/agent/backends/claude/path"),
    ("claude_model", "/agent/backends/claude/model"),
    ("claude_review_model", "/agent/backends/claude/review_model"),
    ("claude_max_budget_usd", "/agent/backends/claude/max_budget_usd"),
    ("orchestrate", "/agent/backends/claude/orchestrate"),
    ("orchestrator_model", "/agent/backends/claude/orchestrator_model"),
    ("implementer_model", "/agent/backends/claude/implementer_model"),
    ("helper_model", "/agent/backends/claude/helper_model"),
    ("claude_config_dir", "/agent/backends/claude/config_dir"),
    ("codex_path", "/agent/backends/codex/path"),
    ("codex_model", "/agent/backends/codex/model"),
    ("codex_review_model", "/agent/backends/codex/review_model"),
    ("codex_effort", "/agent/backends/codex/effort"),
    ("codex_sandbox", "/agent/backends/codex/sandbox"),
    ("repo_path", "/workspace/repo_path"),
    ("workspace_root", "/workspace/workspace_root"),
    ("base_branch", "/workspace/base_branch"),
    ("author_name", "/workspace/author_name"),
    ("author_email", "/workspace/author_email"),
    ("node_bin_dir", "/workspace/node_bin_dir"),
    ("check_script", "/workspace/check_script"),
    ("test_command", "/workspace/test_command"),
    ("visual_env_file", "/workspace/visual_env_file"),
    ("profile_path", "/profile_path"),
    ("auto_start", "/flow/auto_start"),
    ("poll_seconds", "/flow/poll_seconds"),
    ("max_fix_rounds", "/flow/max_fix_rounds"),
    ("max_review_rounds", "/flow/max_review_rounds"),
    ("max_ci_rounds", "/flow/max_ci_rounds"),
    ("max_diff_lines", "/flow/max_diff_lines"),
    ("large_diff_stops", "/flow/large_diff_stops"),
    ("magnet_stop_globs", "/flow/magnet_stop_globs"),
    ("require_mr_approval", "/flow/require_mr_approval"),
    ("allow_unverified_unchanged_tree", "/flow/allow_unverified_unchanged_tree"),
    ("pipeline_wait_minutes", "/flow/pipeline_wait_minutes"),
    ("check_timeout_minutes", "/flow/check_timeout_minutes"),
    ("bench_enabled", "/flow/bench_enabled"),
    ("bench_pack", "/flow/bench_pack"),
    ("bench_timeout_minutes", "/flow/bench_timeout_minutes"),
    ("auto_resume", "/flow/auto_resume"),
    ("keep_awake", "/flow/keep_awake"),
    ("split_guard_lines", "/flow/split_guard_lines"),
    ("auto_approve", "/flow/auto_approve"),
    ("magnet_small_ok", "/flow/magnet_small_ok"),
    ("magnet_small_lines", "/flow/magnet_small_lines"),
    ("contract_drift_check", "/flow/contract_drift_check"),
    ("cleanup_enabled", "/flow/cleanup_enabled"),
    ("ci_retry_infra_only", "/flow/ci_retry_infra_only"),
    ("base_sync_on_conflict_only", "/flow/base_sync_on_conflict_only"),
];

/// v1 alanının v2 karşılığı (özel dönüşümler dahil). `None`: alan atlanır (v2 varsayılanı kalır).
fn v1_value_to_v2(key: &str, value: &Value) -> Option<Value> {
    match key {
        // Eski kimlikler sayıydı; v2'de sağlayıcıdan bağımsız metin.
        "reviewer_ids" | "assignee_ids" => Some(Value::Array(value.as_array()?.iter().filter_map(|id| match id {
            Value::Number(n) => Some(Value::String(n.to_string())),
            Value::String(s) if !s.trim().is_empty() => Some(Value::String(s.trim().into())),
            _ => None,
        }).collect())),
        // Eski bayrak yalnız Codex seçiliyken Claude'a geçişi açardı; v2'de yedek zinciri.
        "codex_fallback_claude" => Some(if value.as_bool()? { serde_json::json!(["claude"]) } else { serde_json::json!([]) }),
        "profile_path" => Some(match value { Value::Null => Value::String(String::new()), other => other.clone() }),
        _ => Some(value.clone()),
    }
}

fn set_pointer(root: &mut Value, pointer: &str, value: Value) {
    let mut node = root;
    let parts: Vec<&str> = pointer.trim_start_matches('/').split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        if !node.is_object() { *node = Value::Object(Default::default()); }
        let map = node.as_object_mut().expect("nesne");
        if index + 1 == parts.len() { map.insert((*part).into(), value); return; }
        node = map.entry(*part).or_insert_with(|| Value::Object(Default::default()));
    }
}

/// Eski düz ayar (v1) → v2. Saf: dosyaya dokunmaz. Türü uymayan alan atlanır ve v2 varsayılanı kalır (eski okuyucu
/// bozuk dosyada bütün ayarları varsayılana düşürürdü; burada yalnız o alan düşer). Bilinmeyen alanlar taşınmaz.
pub fn migrate_v1_to_v2(v1: Value) -> ConfigV2 {
    let mut out = serde_json::to_value(ConfigV2::default()).expect("varsayılan ayar serileşir");
    let Some(fields) = v1.as_object() else { return ConfigV2::default() };
    for (key, pointer) in V1_FIELD_MAP {
        let Some(value) = fields.get(*key).and_then(|v| v1_value_to_v2(key, v)) else { continue };
        let mut candidate = out.clone();
        set_pointer(&mut candidate, pointer, value);
        if serde_json::from_value::<ConfigV2>(candidate.clone()).is_ok() { out = candidate; }
    }
    let mut config: ConfigV2 = serde_json::from_value(out).unwrap_or_default();
    config.schema_version = CONFIG_SCHEMA_VERSION;
    config
}

/// Ayar dosyası içeriğini okur: `schema_version` yoksa v1 sayılır ve göç edilir. Dönen bool: göç yapıldı.
pub fn parse_config(value: Value) -> Result<(ConfigV2, bool), String> {
    if value.get("schema_version").is_none() { return Ok((migrate_v1_to_v2(value), true)); }
    let mut config: ConfigV2 = serde_json::from_value(value).map_err(|e| e.to_string())?;
    config.schema_version = CONFIG_SCHEMA_VERSION;
    Ok((config, false))
}

/// `config.json`'u okur. Eski biçimse önce aynı klasöre `config.v1.json` yedeği alınır (varsa üstüne yazılmaz), sonra
/// dosya v2 olarak yeniden yazılır. Dosya yoksa ya da okunamazsa varsayılan ayar döner, hiçbir şey yazılmaz.
pub fn load_config_file(path: &Path) -> ConfigV2 {
    let Some(value) = std::fs::read(path).ok().and_then(|data| serde_json::from_slice::<Value>(&data).ok()) else { return ConfigV2::default() };
    let Ok((config, migrated)) = parse_config(value) else { return ConfigV2::default() };
    if migrated {
        let backup = path.with_file_name("config.v1.json");
        let backed_up = backup.exists() || std::fs::copy(path, &backup).is_ok();
        // Yedek alınamadıysa eski dosya yerinde kalır; göç bellekte sürer, sonraki kayıt v2 yazar.
        if backed_up {
            if let Ok(bytes) = serde_json::to_vec_pretty(&config) {
                let temp = path.with_extension("tmp-migrate");
                if std::fs::write(&temp, bytes).is_ok() && std::fs::rename(&temp, path).is_err() { let _ = std::fs::remove_file(&temp); }
            }
        }
    }
    config
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Issue {
    pub id: String,
    pub summary: String,
    pub description: String,
    pub project: String,
    pub kind: String,
    pub state: String,
    pub url: String,
    pub updated: i64,
    /// GitLab'da başlığında iş kodu geçen son MR (Slipway dışı açılmış olsa da).
    #[serde(default)]
    pub mr_url: Option<String>,
    #[serde(default)]
    pub mr_state: Option<String>,
    #[serde(default)]
    pub mr_iid: Option<u64>,
    #[serde(default)]
    pub mr_pipeline: Option<String>,
    #[serde(default)]
    pub mr_merge_status: Option<String>,
    /// MR bu işi teslim ediyor (başlıktaki ana iş kodu); yalnız anılan işlerde false.
    #[serde(default)]
    pub mr_primary: bool,
    /// YouTrack yorumları (silinenler hariç, eskiden yeniye). Kapsam ve kabul ölçütü yorumla değişebilir.
    #[serde(default)]
    pub comments: Vec<IssueComment>,
    /// YouTrack'te bu işin bağlı olduğu (depends on) ve çözülmemiş işler.
    #[serde(default)]
    pub open_dependencies: Vec<String>,
    /// `auto_start` açıkken işin kendiliğinden başlamama nedeni; `None` uygun ya da hesaplanmadı.
    #[serde(default)]
    pub auto_start_block: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct IssueComment {
    pub author: String,
    pub created: i64,
    pub text: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub issue_id: String,
    pub title: String,
    pub branch: String,
    pub base_branch: String,
    pub worktree: String,
    pub status: String,
    pub message: String,
    pub logs: Vec<String>,
    pub mr_url: Option<String>,
    pub mr_iid: Option<u64>,
    pub ci_status: Option<String>,
    pub session_id: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub phase_started_at: Option<String>,
    #[serde(default)]
    pub phase_durations: Vec<PhaseDuration>,
    /// Durunca alınan görüntü; bekleme süresi ilerleme hesabına katılmaz.
    #[serde(default)]
    pub frozen_progress: Option<JobProgress>,
    /// Yalnız pano için hesaplanır, state.json'a yazılmaz.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub progress: Option<JobProgress>,
    #[serde(default)]
    pub fix_round: u32,
    #[serde(default)]
    pub review_round: u32,
    #[serde(default)]
    pub ci_round: u32,
    #[serde(default)]
    pub report: Option<ClaudeReport>,
    #[serde(default)]
    pub checks: Option<CheckSummary>,
    #[serde(default)]
    pub pipeline: Option<PipelineInfo>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub resume_phase: Option<String>,
    /// Son kod turu CI düzeltme turuydu ve bitmedi: bekleyen düzeltme kaybolup "kaldığın yerden devam" olursa da güncel
    /// pipeline yeniden okunur (`rules::resume_is_ci_round`). `None`: alandan önceki kayıt.
    #[serde(default)]
    pub ci_fix_open: Option<bool>,
    /// CI düzeltmesi öncesi güncel CI verisinin ardışık geçici okuma hatası sayısı (`rules::ci_read_step`).
    /// Başarılı okumada, pipeline izlemesi düzeltilecek düşüş olmadan bittiğinde, işin her durma yolunda (okuma sınırı,
    /// yetki reddi, zaman aşımı, MR kapandı, iptal), devam/yeniden denemede, push'ta ve yeni pipeline başlatılınca ya da
    /// uzak daldan yeni uç alınınca sıfırlanır (`lib.rs` `clear_ci_read_failures`).
    #[serde(default)]
    pub ci_read_failures: u32,
    #[serde(default)]
    pub acknowledged: Vec<String>,
    /// Onay ekranında gösterilecek notlar (ör. yeni migration numarası); her stage'de yeniden yazılır.
    #[serde(default)]
    pub approval_notes: Vec<String>,
    #[serde(default)]
    pub commits: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<EvidenceRun>,
    #[serde(default)]
    pub review_session_ids: Vec<String>,
    #[serde(default)]
    pub diff_lines: u32,
    #[serde(default)]
    pub session_started: bool,
    #[serde(default)]
    pub checks_log: String,
    /// Son geçen yerel kontrolün koştuğu çalışma ağacının git ağaç özeti (izlenmeyen dosyalar dahil).
    #[serde(default)]
    pub checks_tree: Option<String>,
    /// Son eksiksiz bulunan incelemenin ağaç özeti.
    #[serde(default)]
    pub reviewed_tree: Option<String>,
    /// Kararsız test şüphesiyle pipeline'ı bir kez yeniden koşturulan commit'ler.
    #[serde(default)]
    pub ci_retried_shas: Vec<String>,
    /// Bu iş, listedeki işlerin MR'ı birleşmeden başlamaz (ör. aynı dosyalara dokunan sıralı işler).
    #[serde(default)]
    pub wait_for: Vec<String>,
    /// İş başına ölçüm; iş bitince ya da durunca `metrics.jsonl`'a bir satır olarak yazılır.
    #[serde(default)]
    pub metrics: JobMetrics,
    /// Son benchmark önce/sonra ölçümü (taban ↔ dal).
    #[serde(default)]
    pub bench: Option<BenchResult>,
    /// Ölçüm gerilemesi için Claude'a bir düzeltme turu verildi mi (ikinci gerileme onay notu olur, iş durmaz).
    #[serde(default)]
    pub bench_fix_used: bool,
    /// Yalnız tabanda doğrulanamayan testler yüzünden açılan son kontrol düzeltme turunda Claude'a giden testler
    /// (`rules::failed_test_key`) ve o kontrolün koştuğu ağaç. Sonraki kontrolde aynı testler yine doğrulanamazsa bir kez
    /// yalnız `allow_unverified_unchanged_tree` açıkken geçilir (`rules::unverified_only_repeat`).
    #[serde(default)]
    pub unverified_sent: Vec<String>,
    #[serde(default)]
    pub unverified_tree: Option<String>,
    /// Bu tek seferlik geçişle geçilen testler; MR notuna ve onay ekranına yazılır, sonraki gerçek kontrolde temizlenir.
    #[serde(default)]
    pub unverified_accepted: Vec<String>,
    /// Kabul ölçütü çizelgesi olmayan (eski şemayla verilmiş) rapor için düzeltme hakkından düşmeyen tur verildi mi.
    #[serde(default)]
    pub criteria_grace_used: bool,
    /// Müdahale gerektiğinde Claude'un önerdiği devam seçenekleri.
    #[serde(default)]
    pub advice: Option<Advice>,
    /// Öneriler hazırlanıyor ya da soru cevaplanıyor (açılışta sıfırlanır).
    #[serde(default)]
    pub advice_pending: bool,
    /// Kullanıcının seçenekler hakkında sorduğu sorular ve Claude'un cevapları.
    #[serde(default)]
    pub advice_chat: Vec<AdviceTurn>,
    /// GitLab'a en son yazılan MR açıklaması; aynı metin tekrar gönderilmez, farklıysa her push'tan sonra güncellenir.
    #[serde(default)]
    pub mr_description_sent: String,
    /// Kullanım sınırında bekleyen iş (`waiting_limit`) bu andan sonra kendiliğinden yeniden denenir (RFC 3339).
    #[serde(default)]
    pub retry_at: Option<String>,
    /// Son bağımsız inceleme eksiksiz bitti (otomatik onay koşulu). Kabul edilen eksik ya da tamamlanamayan incelemede false.
    #[serde(default)]
    pub review_complete: bool,
    /// Son eksiksiz incelemenin riskleri (otomatik onayı engeller).
    #[serde(default)]
    pub review_risks: Vec<String>,
    /// Claude'un son raporundaki `mr.notes`, Slipway not eklemeden önceki hâli. Mıknatıs gerekçesi yalnız burada aranır:
    /// `report.mr.notes`'a Slipway'in kendi notları da eklenir ve dosya adını anabilir (okunmayan diff, kabul edilen eksik).
    #[serde(default)]
    pub claude_notes: String,
    /// Son incelemenin diff'ini okumadan bıraktığı dosyalar; bunlardaki mıknatıs değişikliği onaysız geçmez.
    #[serde(default)]
    pub review_unread: Vec<String>,
    /// Taban dal kırık beklemesi (`base_broken`): MR'da düşen job'lar taban dalın son pipeline'ında da düşüyor.
    #[serde(default)]
    pub base_broken: Option<BaseBroken>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct PhaseDuration {
    pub phase: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_secs: u64,
    /// Kesilen aşama toplam emeğe katılır fakat tarihsel medyana katılmaz.
    pub completed: bool,
}

#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct JobProgress {
    pub percent: u8,
    pub remaining_secs: Option<u64>,
    pub label: String,
    pub phase_name: String,
    pub tone: String,
    pub live: bool,
    pub slot_active: bool,
    pub done_secs: u64,
    pub phase_median_secs: u64,
    pub future_secs: u64,
    pub timeout_secs: Option<u64>,
    pub estimated_at: String,
    pub queue_position: Option<usize>,
    pub estimated_start_at: Option<String>,
}

/// MR'da düşen ve taban dalda da düşen CI job'ları. Taban o job'larda yeşile dönünce iş tabanı eşitleyip sürer.
#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq)]
pub struct BaseBroken {
    /// Beklenen CI job adları (ör. `contract-drift`).
    #[serde(default)]
    pub jobs: Vec<String>,
    /// Kırık görülen taban pipeline'ı; düzelme yalnız daha yeni pipeline'da aranır.
    #[serde(default)]
    pub base_pipeline: u64,
    /// MR açıklamasına eklenen not; iş sürünce açıklamadan çıkarılır.
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub since: String,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct AdviceOption {
    pub label: String,
    pub description: String,
    /// `rework` (talimatla Claude'a geri gönder), `retry` (kaldığı yerden, durma sebebini onaylayarak), `close` (işi kapat).
    pub action: String,
    pub instruction: String,
    pub recommended: bool,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Advice {
    pub summary: String,
    pub options: Vec<AdviceOption>,
    /// Önerinin üretildiği durma mesajı; iş yeniden durduğunda eski öneri gösterilmez.
    pub for_message: String,
    pub created_at: String,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct AdviceTurn {
    pub question: String,
    pub answer: String,
    pub at: String,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct BenchResult {
    pub pack: String,
    /// Ölçülen taban: işin dalının origin/<taban> ile ortak atası.
    pub base_sha: String,
    pub base_dir: String,
    pub after_dir: String,
    /// `benchmark run` çıkış kodu (0 gerileme yok, 1 gerileme, diğerleri koşu sorunu).
    pub rc: i32,
    pub regression: bool,
    /// Vaka/tur bazında yan yana özet (`bench/summary.py`).
    pub summary: String,
    /// Ölçülen çalışma ağacının özeti; ağaç değişmediyse ölçüm tekrarlanmaz.
    pub tree: Option<String>,
    pub finished_at: String,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct JobMetrics {
    pub claude_runs: u32,
    pub claude_turns: u64,
    pub claude_cost_usd: f64,
    pub review_risks: u32,
    pub review_missing: u32,
    pub checks_runs: u32,
    pub checks_s: f64,
    pub approvals: u32,
    pub reworks: u32,
    pub retries: u32,
    /// MR yeşilken taban dalla çakıştı, Slipway kendiliğinden yeniden açtı (elle müdahale sayılmaz).
    pub conflict_reopens: u32,
    pub needs_attention: u32,
    pub approval_wait_s: i64,
    pub awaiting_since: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Persisted {
    pub initialized: bool,
    pub known_ids: std::collections::HashSet<String>,
    pub jobs: Vec<Job>,
    /// Açık tutulan işlerde YouTrack'te geri açılmış birleşik MR'lar (`ABC-780!364`) ve kaç kez açıldıkları
    /// (`rules::KEEP_OPEN_MAX_REOPENS`). İş kaydı arşive taşınsa da kalır. Eski liste biçimi de okunur (her biri 1 kez).
    #[serde(default, deserialize_with = "reopened_counts")]
    pub reopened_mrs: std::collections::HashMap<String, u32>,
    /// Codex kullanım sınırının kalkacağı an (RFC 3339). O ana dek Codex seçiliyse aşamalar Claude ile koşar.
    #[serde(default)]
    pub codex_limited_until: Option<String>,
    /// Onaylanmış depo profilleri: profil dosyasının yolu → içeriğinin SHA-256 karması. Depodan okunan profil ilk kez
    /// görüldüğünde ya da değiştiğinde iş `profile_approval` ile durur, kullanıcı onaylayınca buraya yazılır.
    #[serde(default)]
    pub approved_profiles: std::collections::HashMap<String, String>,
}

fn reopened_counts<'de, D: serde::Deserializer<'de>>(d: D) -> Result<std::collections::HashMap<String, u32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Form { Counts(std::collections::HashMap<String, u32>), Keys(Vec<String>) }
    Ok(match Form::deserialize(d)? {
        Form::Counts(map) => map,
        Form::Keys(keys) => keys.into_iter().map(|k| (k, 1)).collect(),
    })
}

#[derive(Clone, Serialize)]
pub struct Dashboard {
    pub config: Config,
    pub issues: Vec<Issue>,
    pub jobs: Vec<Job>,
    pub has_tracker_token: bool,
    pub has_host_token: bool,
    /// Token varlığı okundu mu (açılışta anahtar zinciri arka planda okunur); false iken arayüz "eksik" demez.
    pub tokens_checked: bool,
    pub initialized: bool,
    /// Son kalıntı temizliği (ya da önizlemesi); bu oturumda hiç koşmadıysa `None`.
    pub last_cleanup: Option<CleanupSummary>,
    /// Codex kullanım sınırı sürüyorsa kalkacağı an (RFC 3339); geçmişse ya da yoksa `None`.
    pub codex_limited_until: Option<String>,
    /// Depo profili onay bekliyorsa: çalıştırılacak betikler ve ek yasaklar (onaylanmış ya da yerleşik profilde `None`).
    pub profile_approval: Option<crate::profile::ProfileApproval>,
}

/// Kalıntı temizliğinin özeti. `dry_run` ise hiçbir şey silinmedi, listeler silinecek olanlardır.
#[derive(Clone, Serialize, Debug, Default)]
pub struct CleanupSummary {
    pub at: String,
    pub dry_run: bool,
    pub worktrees: Vec<String>,
    pub branches: Vec<String>,
    pub stacks: Vec<String>,
    pub dirs: Vec<String>,
    pub check_files: usize,
    pub patches: Vec<String>,
    /// Silinen (önizlemede silinecek) klasörlerin diskteki boyutu.
    pub bytes: u64,
    pub kept: Vec<String>,
    pub errors: Vec<String>,
    /// `state-archive.jsonl`'a taşınan iş kayıtlarının iş kimlikleri.
    pub archived: Vec<String>,
}

#[derive(Serialize)]
pub struct CheckResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Arayüze giden denetim satırı: satır adı Türkçe kalır, arayüz kararlı `code` alanına göre çevirir.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct CheckRow {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub code: &'static str,
}

impl From<CheckResult> for CheckRow {
    fn from(check: CheckResult) -> Self {
        let code = check_code(&check.name);
        Self { name: check.name, ok: check.ok, detail: check.detail, code }
    }
}

pub fn check_rows(checks: Vec<CheckResult>) -> Vec<CheckRow> { checks.into_iter().map(CheckRow::from).collect() }

/// Bağlantı denetimi satırının kararlı kodu (satır adlarından türetilir). Tanınmayan satırda boş döner.
pub fn check_code(name: &str) -> &'static str {
    match name {
        "Proje profili" => "profile",
        "YouTrack API" | "Jira API" => "tracker_api",
        "YouTrack alanları" | "Jira alanları" => "tracker_fields",
        "Jira arama" => "tracker_search",
        "GitHub birleştirme ayarı" => "host_merge",
        "Git remote" => "git_remote",
        "Claude Code" | "Codex" | "Gemini CLI" | "opencode" => "agent_cli",
        "İnceleme turları" => "review_rounds",
        "Node 20" => "node",
        "Görsel doğrulama hesabı" => "visual_account",
        "Kontrol betiği" => "check_script",
        _ if name.ends_with(" MR okuma") || name.ends_with(" PR okuma") => "host_read",
        _ if name.ends_with(" kullanıcılar") => "host_users",
        _ => "",
    }
}

// ── Claude rapor sözleşmesi ───────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct ClaudeReport {
    pub status: String,
    pub blocked_reason: Option<String>,
    pub files: Vec<String>,
    pub commit_title: String,
    pub commit_body: String,
    pub mr: MrSections,
    pub migration_added: bool,
    pub magnet_files: Vec<String>,
    pub new_env_vars: Vec<String>,
    pub prompt_text_touched: bool,
    pub roadmap_item: Option<String>,
    /// Kural ekleyen MR'ın karne kanıtı; CI'daki `rule-evidence-check` bunu arar.
    pub rule_evidence: Option<RuleEvidence>,
    /// Kabul ölçütü çizelgesi: iş açıklaması ve yorumlardan çıkarılan her ölçüt, durumu ve kanıtı.
    pub criteria: Vec<CriterionCheck>,
    /// `status: "split"` raporunda bölme önerisi (tahmini boyut ve parçalar).
    pub split_plan: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct CriterionCheck {
    pub criterion: String,
    /// `met`, `not_met` ya da `deferred` (yalnız yerelde doğrulanamayan ölçüt; kanıt alanında gerekçe).
    pub status: String,
    pub evidence: String,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct RuleEvidence {
    pub case: Option<String>,
    pub before_after: Option<String>,
    pub exempt: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct MrSections {
    pub what: String,
    pub tests_run: Vec<TestRun>,
    pub red_evidence: Option<String>,
    pub notes: String,
    pub out_of_scope: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct TestRun {
    pub command: String,
    pub result: String,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct ReviewVerdict {
    pub complete: bool,
    pub missing: Vec<String>,
    pub risks: Vec<String>,
    /// İnceleyicinin gerçekten okuduğu dosyalar; Slipway değişen dosyaların hepsinin okunduğunu denetler.
    pub files_reviewed: Vec<String>,
}

// ── check.sh çıktısı ──────────────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct CheckSummary {
    pub ok: bool,
    pub ok_strict: bool,
    pub infra_error: bool,
    pub infra_message: Option<String>,
    pub worktree: String,
    pub base_ref: String,
    pub base_sha: String,
    pub head_sha: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_s: f64,
    pub node_version: String,
    pub runner_image: String,
    pub areas: Vec<String>,
    pub diff_lines: u32,
    pub blast_radius_files: Vec<String>,
    pub migrations_added: Vec<String>,
    pub steps: Vec<CheckStep>,
    pub failed_tests: Vec<FailedTest>,
    pub warnings: Vec<String>,
    pub failures_md: String,
    /// Taban sınıflandırması (kabuk `parse_results.py`): done | partial | skipped | not_needed. Boş: eski özet, bilinmiyor.
    pub baseline: String,
    pub baseline_reason: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct CheckStep {
    pub name: String,
    pub ok: bool,
    pub duration_s: f64,
    pub summary: String,
    pub log_path: String,
    /// Adım altyapı adımı (compose-up, role-setup, 137 ile ölen adım); düşerse kod değil ortam sorunudur.
    pub infra: bool,
    /// Adım süre sınırında öldürüldü (`SLIPWAY_TIMEOUT`). Altyapı sayılmaz: koddan kaynaklı asılma Claude'a gider.
    pub timeout: bool,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct FailedTest {
    pub file: String,
    pub name: String,
    pub step: String,
    pub area: String,
    pub message: String,
    pub related: Option<bool>,
    pub classification: String,
    pub reason: String,
    /// classify.py: eş yükteki ardışık taban/dal sonuçları; eksik ölçüm null gelir.
    pub timing_pairs: Vec<TimingPair>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
pub struct TimingPair {
    pub base: Option<String>,
    pub head: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct EvidenceRun {
    pub round: String,
    pub summary: CheckSummary,
    pub at: String,
}

// ── GitLab pipeline ───────────────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct PipelineInfo {
    pub id: u64,
    pub sha: String,
    pub status: String,
    pub web_url: String,
    pub failed_jobs: Vec<FailedJob>,
    pub updated_at: String,
}

#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct FailedJob {
    pub id: u64,
    pub name: String,
    pub stage: String,
    pub allow_failure: bool,
    pub web_url: String,
    /// GitLab job `failure_reason` (ör. `script_failure`, `runner_system_failure`); eski kayıtta boş.
    pub failure_reason: String,
}

// ── Aşamalar ve durma sebepleri ───────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Prepare,
    Code,
    LocalChecks,
    /// Benchmark önce/sonra ölçümü (yerel kontrollerden sonra, incelemeden önce).
    Bench,
    Review,
    Stage,
    Commit,
    SyncBase,
    Push,
    CreateMr,
    WatchCi,
    Done,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Prepare => "prepare",
            Phase::Code => "code",
            Phase::LocalChecks => "local_checks",
            Phase::Review => "review",
            Phase::Bench => "bench",
            Phase::Stage => "stage",
            Phase::Commit => "commit",
            Phase::SyncBase => "sync_base",
            Phase::Push => "push",
            Phase::CreateMr => "create_mr",
            Phase::WatchCi => "watch_ci",
            Phase::Done => "done",
        }
    }

    pub fn parse(value: &str) -> Option<Phase> {
        Some(match value {
            "prepare" => Phase::Prepare,
            "code" => Phase::Code,
            "local_checks" => Phase::LocalChecks,
            "review" => Phase::Review,
            "bench" => Phase::Bench,
            "stage" => Phase::Stage,
            "commit" => Phase::Commit,
            "sync_base" => Phase::SyncBase,
            "push" => Phase::Push,
            "create_mr" => Phase::CreateMr,
            "watch_ci" => Phase::WatchCi,
            "done" => Phase::Done,
            _ => return None,
        })
    }
}

pub mod stop_reason {
    pub const MIGRATION_ADDED: &str = "migration_added";
    pub const MAGNET_FILES: &str = "magnet_files";
    pub const SECRET_FILES: &str = "secret_files";
    pub const DIFF_TOO_LARGE: &str = "diff_too_large";
    pub const CLAUDE_BLOCKED: &str = "claude_blocked";
    pub const UNLISTED_CHANGES: &str = "unlisted_changes";
    pub const MAX_FIX_ROUNDS: &str = "max_fix_rounds";
    pub const MAX_REVIEW_ROUNDS: &str = "max_review_rounds";
    pub const MAX_CI_ROUNDS: &str = "max_ci_rounds";
    pub const MERGE_CONFLICT: &str = "merge_conflict";
    pub const PIPELINE_TIMEOUT: &str = "pipeline_timeout";
    pub const INFRA_ERROR: &str = "infra_error";
    pub const APP_RESTART: &str = "app_restart";
    pub const ERROR: &str = "error";
    pub const UNVERIFIED_CHECKS: &str = "unverified_checks";
    /// Kod değişmeden aynı aşamaya tekrar tekrar dönüldü (döngü bekçisi).
    pub const LOOP_DETECTED: &str = "loop_detected";
    /// Claude kullanım sınırı doldu; iş `waiting_limit` durumunda sıfırlanmayı bekler.
    pub const USAGE_LIMIT: &str = "usage_limit";
    /// Kabul ölçütü çizelgesi ya da yeni testlerin koşu kanıtı düzeltme turlarından sonra da eksik.
    pub const INCOMPLETE: &str = "incomplete";
    /// İlk turda iş bölünmeli göründü; kullanıcı kararı bekleniyor (onaylanırsa tek parça sürer, bir daha sorulmaz).
    pub const SPLIT_PROPOSED: &str = "split_proposed";
    /// MR'da düşen job'lar taban dalda da düşüyor; iş `base_broken` durumunda tabanın düzelmesini bekler.
    pub const BASE_BROKEN: &str = "base_broken";
    /// Durma sebebi değil, onay anahtarı: push ve MR için kullanıcı onayı verildi.
    pub const MR_APPROVAL: &str = "mr_approval";
    /// Depodan okunan proje profili ilk kez görüldü ya da değişti; betikler kullanıcı onayı olmadan koşmaz.
    pub const PROFILE_APPROVAL: &str = "profile_approval";
}

/// Akıştaki (bitmemiş) durumlar. Açılışta needs_attention'a çevrilir; UI'da "aktif" sayılır.
pub const ACTIVE_STATUSES: &[&str] = &[
    "queued", "checking", "preparing", "coding", "fixing", "checking_local", "benchmarking", "reviewing", "staging",
    "committing", "syncing_base", "pushing", "creating_mr", "watching_ci", "ci_fixing", "stopping",
    // eski akış
    "testing",
];

/// Claude kullanım sınırı sıfırlanınca kendiliğinden yeniden denenecek iş. Akışta sayılmaz (açılışta
/// `needs_attention`'a çevrilmez), bekleme açılışta da sürer.
pub const WAITING_LIMIT: &str = "waiting_limit";

/// MR'da düşen CI job'ları taban dalda da düşüyor; yeniden koşturma ve Claude turu açılmaz. Taban o job'larda yeşile
/// dönünce iş kendiliğinden tabanı eşitleyip sürer. Akışta sayılmaz, bekleme açılışta da sürer.
pub const BASE_BROKEN: &str = "base_broken";

/// Claude aboneliğinin kullanım penceresi (Claude Code'un `/usage` ekranındaki oran).
#[derive(Clone, Default, Serialize, Debug, PartialEq)]
pub struct UsageWindow {
    pub utilization: f64,
    pub resets_at: Option<String>,
}

#[derive(Clone, Default, Serialize, Debug, PartialEq)]
pub struct ClaudeUsage {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    pub error: Option<String>,
}

impl ConfigV2 {
    pub fn profile(&self) -> &crate::profile::ProjectProfile { &self.project_profile }
    /// Profilin ad öneki (varsayılan `slipway`): `.<önek>-checks`, `<önek>-<iş>` yığınları.
    pub fn artifact_prefix(&self) -> &str { &self.project_profile.artifact_prefix }
    /// Kontrol betiklerinin worktree kökünde yazdığı klasör (`<kök>/.<önek>-checks`).
    pub fn checks_work_dir(&self) -> std::path::PathBuf { self.project_profile.checks_work_dir(Path::new(self.workspace.workspace_root.trim().trim_end_matches('/'))) }
    pub fn load_profile(&mut self) -> Result<(), String> {
        let local = Some(self.profile_path.trim()).filter(|p| !p.is_empty()).map(Path::new);
        self.project_profile = crate::profile::ProjectProfile::load(Path::new(&self.workspace.repo_path), local)?;
        Ok(())
    }
    pub fn magnet_globs(&self) -> &[String] {
        if self.flow.magnet_stop_globs.is_empty() { &self.profile().magnet_stop_globs } else { &self.flow.magnet_stop_globs }
    }
    pub fn benchmark_enabled(&self) -> bool { self.flow.bench_enabled && self.profile().bench.is_some() }
    pub fn benchmark_pack(&self) -> &str {
        if self.flow.bench_pack.trim().is_empty() { self.profile().bench.as_ref().map(|b| b.pack.as_str()).unwrap_or_default() } else { &self.flow.bench_pack }
    }
    pub fn check_script_path(&self) -> String {
        if !self.workspace.check_script.trim().is_empty() { return self.workspace.check_script.trim().into() }
        self.profile().checks.as_ref().map(|c| c.script.trim()).filter(|s| !s.is_empty())
            .map(|s| Path::new(&self.workspace.repo_path).join(s).to_string_lossy().to_string()).unwrap_or_default()
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/config-v1.json")).expect("fixture JSON")
    }

    /// Testler yalnız geçici klasöre yazar (Application Support'a asla).
    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("slipway-config-{}-{}-{}", name, std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn v1_migration_is_lossless() {
        let v1 = fixture();
        let fields = v1.as_object().unwrap();
        let mapped: HashSet<&str> = V1_FIELD_MAP.iter().map(|(k, _)| *k).collect();
        let pointers: HashSet<&str> = V1_FIELD_MAP.iter().map(|(_, p)| *p).collect();
        assert_eq!(mapped.len(), V1_FIELD_MAP.len(), "v1 alanı iki kez eşlenmiş");
        assert_eq!(pointers.len(), V1_FIELD_MAP.len(), "iki v1 alanı aynı v2 alanına düşüyor");
        // Fixture eski Config'in bütün alanlarını taşır; eşlemede eksik ya da fazla alan kalmamalı.
        assert_eq!(fields.keys().map(String::as_str).collect::<HashSet<_>>(), mapped);
        let migrated = migrate_v1_to_v2(v1.clone());
        let out = serde_json::to_value(&migrated).unwrap();
        assert_eq!(out["schema_version"], 2);
        for (key, pointer) in V1_FIELD_MAP {
            let expected = v1_value_to_v2(key, &fields[*key]).unwrap();
            assert_eq!(out.pointer(pointer), Some(&expected), "{} -> {}", key, pointer);
            // Değer varsayılandan farklı seçildi: alan gerçekten taşındı, varsayılan rastlantısı değil.
            assert_ne!(serde_json::to_value(ConfigV2::default()).unwrap().pointer(pointer), Some(&expected), "{} fixture'da varsayılan", key);
        }
        assert_eq!(migrated.host.reviewers, ["31", "32"]);
        assert_eq!(migrated.host.assignees, ["41"]);
        assert!(migrated.agent.fallback.is_empty() && !migrated.agent.falls_back_to("claude"));
        assert_eq!(migrated.profile_path, "/work/acme/me.toml");
        assert_eq!((migrated.tracker.kind, migrated.host.kind), (TrackerKind::YouTrack, HostKind::GitLab));
        assert_eq!(migrated.tracker.query, "for: me");
        assert_eq!(migrated.ui.locale, "", "seçim yoksa sistem dili");
    }

    #[test]
    fn v2_roundtrips_without_migration() {
        let migrated = migrate_v1_to_v2(fixture());
        let text = serde_json::to_string_pretty(&migrated).unwrap();
        let (again, was_migrated) = parse_config(serde_json::from_str(&text).unwrap()).unwrap();
        assert!(!was_migrated);
        assert_eq!(serde_json::to_value(&again).unwrap(), serde_json::to_value(&migrated).unwrap());
        // Eski düz alan adları v2 çıktısında yer almaz.
        for (key, _) in V1_FIELD_MAP.iter().filter(|(k, _)| *k != "profile_path") {
            assert!(serde_json::from_str::<Value>(&text).unwrap().get(*key).is_none(), "{}", key);
        }
    }

    #[test]
    fn empty_or_partial_v1_gets_defaults() {
        let defaults = serde_json::to_value(ConfigV2::default()).unwrap();
        assert_eq!(serde_json::to_value(migrate_v1_to_v2(json!({}))).unwrap(), defaults);
        assert_eq!(serde_json::to_value(migrate_v1_to_v2(json!(null))).unwrap(), defaults);
        let partial = migrate_v1_to_v2(json!({"youtrack_project": "SHOP", "poll_seconds": "bozuk", "profile_path": null, "reviewer_ids": [7, "8", ""], "bilinmeyen": 1}));
        assert_eq!(partial.tracker.project, "SHOP");
        assert_eq!(partial.flow.poll_seconds, 120, "türü uymayan alan varsayılana düşer, diğerleri kalır");
        assert_eq!(partial.profile_path, "");
        assert_eq!(partial.host.reviewers, ["7", "8"]);
        assert_eq!(partial.agent.fallback, ["claude"], "eski varsayılan: Codex sınırında Claude yedeği açık");
        assert_eq!(partial.tracker.states.closed, TrackerStates::default().closed);
        let (_, migrated) = parse_config(json!({"youtrack_url": "https://y"})).unwrap();
        assert!(migrated, "schema_version yoksa v1 sayılır");
    }

    #[test]
    fn load_backs_up_v1_once_and_rewrites_as_v2() {
        let dir = temp_dir("load");
        let path = dir.join("config.json");
        let original = include_str!("../tests/fixtures/config-v1.json");
        std::fs::write(&path, original).unwrap();
        let config = load_config_file(&path);
        assert_eq!(config.tracker.project, "SHOP");
        assert_eq!(std::fs::read_to_string(dir.join("config.v1.json")).unwrap(), original, "yedek eski dosyanın birebir kopyası");
        let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["schema_version"], 2);
        assert_eq!(written["host"]["repo"], "acme/shop");
        // v2 dosya yeniden okunur, yedek değişmez.
        assert_eq!(load_config_file(&path).workspace.base_branch, "main");
        assert_eq!(std::fs::read_to_string(dir.join("config.v1.json")).unwrap(), original);
        // Var olan yedeğin üstüne yazılmaz.
        std::fs::write(&path, r#"{"youtrack_project":"NEW"}"#).unwrap();
        assert_eq!(load_config_file(&path).tracker.project, "NEW");
        assert_eq!(std::fs::read_to_string(dir.join("config.v1.json")).unwrap(), original);
        // Dosya yoksa ya da bozuksa varsayılan; hiçbir şey yazılmaz.
        let empty = temp_dir("load-missing");
        assert_eq!(load_config_file(&empty.join("config.json")).tracker.project, "");
        std::fs::write(empty.join("config.json"), "{bozuk").unwrap();
        assert_eq!(load_config_file(&empty.join("config.json")).tracker.project, "");
        assert!(!empty.join("config.v1.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn builtin_profile_does_not_depend_on_host() {
        let mut config = ConfigV2 { profile_path: String::new(), ..ConfigV2::default() };
        config.workspace.repo_path = String::new();
        config.host.repo = "acme/app".into();
        config.load_profile().unwrap();
        assert_eq!(config.profile().name, "generic");
        config.host.repo = "acme/shop".into();
        config.load_profile().unwrap();
        assert_eq!(config.profile().name, "generic");
    }

    /// Gerçek kurulumun ayarını salt okur ve kayıpsız göçü denetler; hiçbir şey yazmaz.
    /// `cargo test live_config_migrates_losslessly -- --ignored`
    #[test]
    #[ignore]
    fn live_config_migrates_losslessly() {
        let path = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join("Library/Application Support/dev.slipway.app/config.json");
        let v1: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        if v1.get("schema_version").is_some() { return; }
        let out = serde_json::to_value(migrate_v1_to_v2(v1.clone())).unwrap();
        for (key, value) in v1.as_object().unwrap() {
            let pointer = V1_FIELD_MAP.iter().find(|(k, _)| k == key).unwrap_or_else(|| panic!("eşlenmemiş alan {}", key)).1;
            assert_eq!(out.pointer(pointer), v1_value_to_v2(key, value).as_ref(), "{}", key);
        }
    }
}
