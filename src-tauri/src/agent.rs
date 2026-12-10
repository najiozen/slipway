//! Sağlayıcıdan bağımsız ajan çekirdeği ve mevcut ayar/durum biçiminin bağdaştırıcısı.
pub(crate) mod cli;
pub(crate) mod gemini;
pub(crate) mod opencode;
pub(crate) mod process;
mod registry;
mod types;
pub use registry::{AgentBackend, AgentRegistry, BackendFuture, BackendId, FallbackChain, LimitStore, RunContext, run_with_registry};
pub use registry::BackendId as Backend;
pub use types::{AgentCapabilities, AgentOutcome, AgentRun, ErrorKind, SessionMode, ToolProfile};
use crate::{claude, codex, model::{ClaudeUsage, Config}};
#[cfg(test)]
use crate::rules;
use chrono::{DateTime, Utc};
use std::{path::Path, sync::{atomic::AtomicBool, Mutex}};

pub const CODEX_SESSION_PREFIX: &str = "codex:";
pub const CODEX_LIMIT_TAG: &str = "[ajan:codex] ";
pub const CLAUDE_LIMIT_TAG: &str = "[ajan:claude] ";

pub fn builtin_registry() -> AgentRegistry {
    let mut registry = AgentRegistry::default();
    registry.register(claude::ClaudeBackend).expect("Claude kaydı benzersiz");
    registry.register(codex::CodexBackend).expect("Codex kaydı benzersiz");
    registry.register(gemini::GeminiBackend).expect("Gemini kaydı benzersiz");
    registry.register(opencode::OpencodeBackend).expect("opencode kaydı benzersiz");
    registry
}

pub fn backend(config: &Config) -> Result<BackendId, String> {
    builtin_registry().resolve(&config.agent.backend)
}

/// Ayardaki seçili ajan ve yedek listesinden zincir üretir (seçili ajan ve tekrarlar atlanır); yeni CLI desteği
/// yürütücüyü değiştirmeyi gerektirmez.
pub fn configured_chain(registry: &AgentRegistry, config: &Config) -> Result<FallbackChain, String> {
    let selected = registry.resolve(&config.agent.backend)?;
    let mut ids = vec![selected];
    for name in config.agent.fallback.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        let id = registry.resolve(name)?;
        if !ids.contains(&id) { ids.push(id); }
    }
    FallbackChain::new(ids)
}

/// Gemini CLI ve opencode için bağlantı denetimi satırları: komut PATH'te mi, sürümü okunuyor mu, salt okunur turlar
/// hangi ajana gidecek. Claude ve Codex için boş döner (mevcut denetim satırı kullanılır).
pub async fn cli_checks(config: &Config, selected: BackendId) -> Vec<crate::model::CheckResult> {
    use crate::model::CheckResult;
    let (name, configured, default) = match selected {
        gemini::GEMINI => ("Gemini CLI", &config.agent.backends.gemini.path, "gemini"),
        opencode::OPENCODE => ("opencode", &config.agent.backends.opencode.path, "opencode"),
        _ => return Vec::new(),
    };
    let mut checks = vec![match cli::find_executable(configured, default, config) {
        None => CheckResult { name: name.into(), ok: false, detail: format!("`{}` bulunamadı (PATH ya da verilen yol). {} kurun veya Ayarlar'da komutun tam yolunu yazın.", configured.trim(), name) },
        Some(path) => {
            let mut command = tokio::process::Command::new(&path);
            command.arg("--version").stdin(std::process::Stdio::null()).kill_on_drop(true);
            match tokio::time::timeout(std::time::Duration::from_secs(10), command.output()).await {
                Ok(Ok(output)) if output.status.success() => CheckResult { name: name.into(), ok: true, detail: format!("{} ({})", String::from_utf8_lossy(&output.stdout).trim(), path.display()) },
                _ => CheckResult { name: name.into(), ok: false, detail: format!("Komut bulundu ama `--version` çalışmadı: {}", path.display()) },
            }
        }
    }];
    let registry = builtin_registry();
    checks.push(match configured_chain(&registry, config).and_then(|chain| chain.for_tools(&registry, ToolProfile::ReadOnly)) {
        Ok((chain, _)) => CheckResult { name: "İnceleme turları".into(), ok: true,
            detail: format!("{} salt okunur kip sunmuyor; inceleme ve öneri turları {} ile koşar.", name, registry.get(chain.ids()[0]).map(|b| b.name()).unwrap_or("?")) },
        Err(error) => CheckResult { name: "İnceleme turları".into(), ok: false, detail: error },
    });
    checks
}

pub fn codex_limit_active(until: Option<&str>, now: DateTime<Utc>) -> bool { registry::limit_active(until, now) }

struct LegacyCodexLimit<'a>(&'a Mutex<Option<String>>);
impl LimitStore for LegacyCodexLimit<'_> {
    fn get(&self, backend: BackendId) -> Option<String> {
        if backend == Backend::Codex { self.0.lock().unwrap_or_else(|e| e.into_inner()).clone() } else { None }
    }
    fn set(&self, backend: BackendId, until: String) {
        if backend == Backend::Codex { *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(until); }
    }
}

pub fn strip_limit_tag(error: &str) -> String {
    regex::Regex::new(r"\[ajan:[a-z0-9_-]+\] ").expect("sabit desen").replace_all(error, "").into_owned()
}

/// Eski state.json alanını koşu sırasında hemen günceller; çağıran kalıcılaştırır.
pub async fn run_agent(config: &Config, worktree: &Path, run: &mut AgentRun, cancel: &AtomicBool,
    mut log: impl FnMut(String) + Send, mut on_session: impl FnMut(&str) + Send, codex_limit: &Mutex<Option<String>>,
) -> Result<AgentOutcome, String> {
    let registry = builtin_registry();
    let chain = configured_chain(&registry, config)?;
    run_with_registry(&registry, &chain, RunContext { config, worktree, run, cancel, log: &mut log, on_session: &mut on_session }, &LegacyCodexLimit(codex_limit)).await
}

pub async fn usage(client: &reqwest::Client, config: &Config) -> ClaudeUsage {
    let registry = builtin_registry();
    // Eski kullanım komutu, tanınmayan ayarda da Claude hesabını okuyordu.
    let selected = registry.resolve(&config.agent.backend).unwrap_or(Backend::Claude);
    let result = match registry.get(selected) {
        Ok(backend) => backend.usage(client, config).await,
        Err(error) => Err(error),
    };
    result.unwrap_or_else(|error| ClaudeUsage { error: Some(error), ..Default::default() })
}

/// Kullanım sınırı hatasını hangi backend verdi (iş mesajı için): hatayı üreten backend'in etiketinden okunur.
/// Claude sınırı Codex sınırı sürerken geldiyse ikisi de dolu.
pub fn limit_owner(config: &Config, error: &str, codex_limited_until: Option<&str>, now: DateTime<Utc>) -> &'static str {
    for (tag, name) in [("[ajan:gemini] ", "Gemini CLI"), ("[ajan:opencode] ", "opencode")] { if error.contains(tag) { return name; } }
    let codex_selected = backend(config).ok() == Some(Backend::Codex);
    let by_codex = if error.contains(CODEX_LIMIT_TAG) { true } else if error.contains(CLAUDE_LIMIT_TAG) { false }
        else { codex_selected && !(config.agent.falls_back_to("claude") && codex_limit_active(codex_limited_until, now)) };
    if by_codex { "Codex" } else if codex_selected && codex_limit_active(codex_limited_until, now) { "Codex ve Claude" } else { "Claude" }
}

#[cfg(test)]
fn prepare_session(run: &mut AgentRun, selected: &BackendId) { builtin_registry().prepare_session(run, *selected); }
#[cfg(test)]
fn route(config: &Config, until: Option<&str>, now: DateTime<Utc>) -> Result<BackendId, String> {
    let registry = builtin_registry();
    let chain = configured_chain(&registry, config)?;
    let limit = Mutex::new(until.map(str::to_string));
    Ok(chain.ids()[chain.start_index(&LegacyCodexLimit(&limit), now)])
}
#[cfg(test)]
fn falls_back_to_claude(config: &Config, error: &str) -> bool { config.agent.falls_back_to("claude") && rules::is_usage_limit_error(error) }
#[cfg(test)]
fn tag_limit(error: String, backend: BackendId) -> String {
    if rules::is_usage_limit_error(&error) { registry::tag_limit(error, backend) } else { error }
}
#[cfg(all(test, unix))]
use process::has_uncommitted_changes;
#[cfg(test)]
use crate::claude::ClaudeRun;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::ToolProfile;
    use tokio::time::Duration;

    #[tokio::test]
    async fn dispatch_selects_only_configured_executable() {
        for name in ["claude", "codex"] {
            let config = { let mut c = Config::default(); c.agent.backend = name.into(); c.agent.backends.claude.path = "/missing/slipway-claude".into(); c.agent.backends.codex.path = "/missing/slipway-codex".into(); c };
            let mut run = ClaudeRun { label: "test".into(), issue_id: String::new(), prompt: String::new(), session: SessionMode::New("test".into()), max_turns: 1, timeout: Duration::from_secs(1), tools: ToolProfile::ReadOnly, schema: None };
            let error = run_agent(&config, Path::new("."), &mut run, &AtomicBool::new(false), |_| {}, |_| {}, &Mutex::new(None)).await.unwrap_err();
            assert!(error.starts_with(if name == "claude" { "Claude Code başlatılamadı" } else { "Codex başlatılamadı" }), "{}", error);
        }
        assert_eq!(backend(&Config::default()).unwrap(), Backend::Claude);
        assert!(backend(&{ let mut c = Config::default(); c.agent.backend = "typo".into(); c }).is_err());
    }

    #[test]
    fn new_backends_resolve_and_own_their_limit_messages() {
        let registry = builtin_registry();
        for name in ["gemini", "opencode"] {
            let config = { let mut c = Config::default(); c.agent.backend = name.into(); c.agent.fallback = vec!["codex".into()]; c };
            assert_eq!(backend(&config).unwrap().as_str(), name);
            assert_eq!(configured_chain(&registry, &config).unwrap().ids().len(), 2);
        }
        let config = { let mut c = Config::default(); c.agent.backend = "gemini".into(); c };
        assert_eq!(limit_owner(&config, "[ajan:gemini] Gemini CLI usage limit: 429", None, Utc::now()), "Gemini CLI");
        assert_eq!(limit_owner(&config, "[ajan:opencode] rate limit", None, Utc::now()), "opencode");
        assert_eq!(limit_owner(&Config::default(), "[ajan:claude] hit your limit", None, Utc::now()), "Claude");
        let old: Config = serde_json::from_value(serde_json::json!({"agent": {"backend": "opencode"}})).unwrap();
        assert_eq!(old.agent.backends.gemini.path, "gemini");
        assert_eq!(old.agent.backends.opencode.path, "opencode");
        assert_eq!(old.agent.backends.opencode.timeout_minutes, 0);
    }

    #[test]
    fn old_config_gets_backend_defaults_and_roundtrips() {
        let old = crate::model::migrate_v1_to_v2(serde_json::json!({"claude_path":"custom","keep_open_issues":["ABC-780"]}));
        assert_eq!(old.agent.backend, "claude");
        assert_eq!(old.agent.backends.claude.path, "custom");
        assert_eq!(old.agent.backends.codex.path, "codex");
        assert_eq!(old.agent.backends.codex.model, "gpt-6.1-sol");
        assert_eq!(old.agent.backends.codex.review_model, "gpt-6-astra");
        assert_eq!(old.agent.backends.codex.effort, "high");
        assert_eq!(old.agent.backends.codex.sandbox, "workspace-write");
        assert_eq!(old.agent.fallback, ["claude"], "eski ayarda Claude yedeği açık gelir");
        let mut value = serde_json::to_value(&old).unwrap();
        value["agent"]["backend"] = "codex".into();
        let restored: Config = serde_json::from_value(value).unwrap();
        assert_eq!(restored.agent.backend, "codex");
        assert_eq!(restored.tracker.keep_open_issues, ["ABC-780"]);
    }

    #[test]
    fn backend_switch_starts_fresh_but_same_backend_resumes() {
        for (id, selected, fresh) in [("claude-id", Backend::Codex, true), ("codex:id", Backend::Claude, true), ("codex:id", Backend::Codex, false), ("claude-id", Backend::Claude, false)] {
            let mut run = ClaudeRun { label: "test".into(), issue_id: String::new(), prompt: "rules".into(), session: SessionMode::Resume(id.into()), max_turns: 1, timeout: Duration::from_secs(1), tools: ToolProfile::Coding, schema: None };
            prepare_session(&mut run, &selected);
            assert_eq!(matches!(run.session, SessionMode::New(_)), fresh);
            assert!(run.prompt.starts_with("rules"));
            assert_eq!(run.prompt.contains("Backend değişti"), fresh);
        }
    }

    #[test]
    fn routing_sends_phases_to_claude_while_codex_is_limited() {
        let now = DateTime::parse_from_rfc3339("2026-11-19T12:00:00+03:00").unwrap().with_timezone(&Utc);
        let codex = { let mut c = Config::default(); c.agent.backend = "codex".into(); c };
        let later = Some("2026-11-19T14:00:00+03:00");
        let past = Some("2026-11-19T11:00:00+03:00");
        assert_eq!(route(&codex, None, now).unwrap(), Backend::Codex);
        assert_eq!(route(&codex, later, now).unwrap(), Backend::Claude);
        assert_eq!(route(&codex, past, now).unwrap(), Backend::Codex, "sınır kalkınca Codex'e döner");
        assert_eq!(route(&codex, Some("bozuk"), now).unwrap(), Backend::Codex);
        let no_fallback = { let mut c = codex.clone(); c.agent.fallback = Vec::new(); c };
        assert_eq!(route(&no_fallback, later, now).unwrap(), Backend::Codex, "yedek kapalıysa bugünkü bekleme davranışı");
        assert_eq!(route(&Config::default(), later, now).unwrap(), Backend::Claude);
        let limit = "Codex başarısız: You’ve hit your usage limit. ... try again at 1:59 PM.";
        assert!(falls_back_to_claude(&codex, limit));
        assert!(!falls_back_to_claude(&no_fallback, limit));
        assert!(!falls_back_to_claude(&codex, "Codex başarısız: connection reset by peer"));
        // İkisi de doluysa iş WAITING_LIMIT'e düşer; mesaj iki backend'i de adlandırır.
        let codex_err = tag_limit(limit.into(), Backend::Codex);
        let claude_err = tag_limit("Claude Code hata bildirdi: You've hit your session limit · resets 5pm".into(), Backend::Claude);
        assert_eq!(limit_owner(&codex, &codex_err, None, now), "Codex");
        assert_eq!(limit_owner(&codex, &claude_err, later, now), "Codex ve Claude");
        assert_eq!(limit_owner(&codex, &claude_err, None, now), "Claude");
        // Depo yolu /Codex içerse de Claude'un sınırı Claude'a yazılır.
        let in_path = tag_limit("Claude Code /Users/alice/src/Codex-app: You've hit your session limit".into(), Backend::Claude);
        assert_eq!(limit_owner(&Config::default(), &in_path, None, now), "Claude");
        assert_eq!(limit_owner(&Config::default(), "You've hit your session limit · resets 5pm", later, now), "Claude");
        assert_eq!(strip_limit_tag(&codex_err), limit);
        assert_eq!(tag_limit("connection reset".into(), Backend::Codex), "connection reset", "sınır dışı hatalar etiketlenmez");
        assert_eq!(tag_limit(codex_err.clone(), Backend::Claude), codex_err, "iki kez etiketlenmez");
    }

    #[cfg(unix)]
    fn fake(dir: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_limit_reruns_phase_on_claude_and_records_reset() {
        let dir = std::env::temp_dir().join(format!("slipway-fallback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let codex = fake(&dir, "codex", "cat >/dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"t1\"}' '{\"type\":\"turn.failed\",\"error\":{\"message\":\"You’ve hit your usage limit. Try again in 3 hours.\"}}'\nexit 1");
        let claude = fake(&dir, "claude", "printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"from claude\",\"session_id\":\"c1\",\"num_turns\":1,\"total_cost_usd\":0}'");
        let config = { let mut c = Config::default(); c.agent.backend = "codex".into(); c.agent.backends.codex.path = codex; c.agent.backends.claude.path = claude.clone(); c };
        let limit = Mutex::new(None);
        let mut run = ClaudeRun { label: "test".into(), issue_id: String::new(), prompt: "rules".into(), session: SessionMode::New("local".into()), max_turns: 1, timeout: Duration::from_secs(10), tools: ToolProfile::ReadOnly, schema: None };
        let mut logs = Vec::new();
        let mut sessions = Vec::new();
        let outcome = run_agent(&config, &dir, &mut run, &AtomicBool::new(false), |l| logs.push(l), |id| sessions.push(id.to_string()), &limit).await.unwrap();
        assert_eq!(outcome.text, "from claude");
        let until = limit.lock().unwrap().clone().unwrap();
        let hours = (DateTime::parse_from_rfc3339(&until).unwrap().with_timezone(&Utc) - Utc::now()).num_minutes();
        assert!((175..=182).contains(&hours), "{}", hours);
        assert!(logs.iter().any(|l| l.starts_with("Codex kullanım sınırı doldu (kalkış ") && l.ends_with("aşama Claude ile sürüyor.")), "{:?}", logs);
        assert_eq!(sessions.first().map(String::as_str), Some("codex:t1"));
        assert!(!sessions.last().unwrap().starts_with("codex:"), "Claude yeni oturumla başlar");
        assert!(run.prompt.contains("Backend değişti"));
        // Sınır sürerken sonraki aşama Codex'i hiç denemez.
        let broken = { let mut c = config.clone(); c.agent.backends.codex.path = "/missing/slipway-codex".into(); c };
        let mut next = ClaudeRun { label: "test".into(), issue_id: String::new(), prompt: "p".into(), session: SessionMode::Resume("codex:t1".into()), max_turns: 1, timeout: Duration::from_secs(10), tools: ToolProfile::ReadOnly, schema: None };
        let mut logs = Vec::new();
        assert_eq!(run_agent(&broken, &dir, &mut next, &AtomicBool::new(false), |l| logs.push(l), |_| {}, &limit).await.unwrap().text, "from claude");
        assert!(logs.iter().any(|l| l.starts_with("Codex kullanım sınırı sürüyor")));
        // Yedek kapalıysa hata olduğu gibi döner (WAITING_LIMIT yolu).
        let off = { let mut c = config; c.agent.fallback = Vec::new(); c };
        let mut run = ClaudeRun { label: "test".into(), issue_id: String::new(), prompt: "p".into(), session: SessionMode::New("x".into()), max_turns: 1, timeout: Duration::from_secs(10), tools: ToolProfile::ReadOnly, schema: None };
        let error = run_agent(&off, &dir, &mut run, &AtomicBool::new(false), |_| {}, |_| {}, &Mutex::new(None)).await.unwrap_err();
        assert!(crate::rules::is_usage_limit_error(&error));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_warns_about_uncommitted_codex_changes() {
        let dir = std::env::temp_dir().join(format!("slipway-fallback-dirty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(["init", "-q"]).status().unwrap().success());
        assert!(!has_uncommitted_changes(&dir).await);
        std::fs::write(dir.join("half.txt"), "codex").unwrap();
        assert!(has_uncommitted_changes(&dir).await);
        let tools = dir.join("bin");
        std::fs::create_dir_all(&tools).unwrap();
        let codex = fake(&tools, "codex", "cat >/dev/null\nprintf '%s\\n' '{\"type\":\"turn.failed\",\"error\":{\"message\":\"You’ve hit your usage limit. Try again in 3 hours.\"}}'\nexit 1");
        let claude = fake(&tools, "claude", "printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"c1\",\"num_turns\":1,\"total_cost_usd\":0}'");
        let config = { let mut c = Config::default(); c.agent.backend = "codex".into(); c.agent.backends.codex.path = codex; c.agent.backends.claude.path = claude; c };
        let mut run = ClaudeRun { label: "test".into(), issue_id: String::new(), prompt: "p".into(), session: SessionMode::New("local".into()), max_turns: 1, timeout: Duration::from_secs(10), tools: ToolProfile::Coding, schema: None };
        let mut logs = Vec::new();
        run_agent(&config, &dir, &mut run, &AtomicBool::new(false), |l| logs.push(l), |_| {}, &Mutex::new(None)).await.unwrap();
        assert!(logs.iter().any(|l| l.starts_with("Uyarı: Codex koşusundan kalan kaydedilmemiş değişiklikler var")), "{:?}", logs);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
