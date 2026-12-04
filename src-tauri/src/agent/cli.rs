//! Şema zorlamayan, JSONL akışı veren CLI'ler (Gemini CLI, opencode) için ortak yürütücü. Süreç ağacı, zaman aşımı,
//! iptal ve ortam izin listesi Codex yürütücüsüyle aynı kurallara uyar.
use super::process::{agent_env_key_allowed, inherited_agent_env, job_env, teardown_claude_stack, ProcessTree, SNAPSHOT_EVERY};
use super::{AgentOutcome, AgentRun, SessionMode, ToolProfile};
use crate::{model::Config, rules};
use serde_json::Value;
use std::{path::{Path, PathBuf}, process::Stdio, sync::atomic::{AtomicBool, Ordering}};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, process::Command, time::{timeout, Duration}};

/// Akış ayrıştırıcısı: her JSONL satırını işler, günlük satırı döndürür.
pub(crate) trait StreamParser: Default + Send {
    fn event(&mut self, line: &str) -> Option<String>;
    fn session_id(&self) -> Option<&str>;
    /// CLI başarılı bir son olay yazdı mı.
    fn completed(&self) -> bool;
    /// Son olay geldi mi: gelirse süreç 30 sn içinde çıkmazsa kapatılır. Ara adım olayları bunu tetiklememeli.
    fn finished(&self) -> bool { self.completed() }
    fn error(&self) -> Option<&str>;
    /// Hâlâ koşan son kabuk komutu (zaman aşımında test beklemesini ayırmak için).
    fn running_command(&self) -> Option<&str> { None }
    fn outcome(self) -> AgentOutcome;
}

pub(crate) struct CliSpec {
    pub name: &'static str,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub stdin: String,
    pub session_prefix: &'static str,
    /// Bu CLI'ye özgü, gizli olmayan ek ortam anahtarları (ör. yapılandırma klasörü).
    pub env_extra: &'static [&'static str],
    /// Slipway'in bu CLI'ye koyduğu değerler (ör. opencode izin yapılandırması); süzgeçten sonra yazılır.
    pub env: Vec<(String, String)>,
    /// CLI'ye özgü kullanım sınırı metni; tanınırsa hata ortak kuralların tanıdığı biçime getirilir.
    pub is_limit: fn(&str) -> bool,
    pub timeout: Duration,
}

/// Ayar boşsa ya da yalnız komut adıysa PATH'te (işin PATH'i dahil) aranır; tam yol verilmişse dosya olmalı.
pub fn find_executable(configured: &str, default_name: &str, config: &Config) -> Option<PathBuf> {
    let name = if configured.trim().is_empty() { default_name } else { configured.trim() };
    let path = Path::new(name);
    if path.components().count() > 1 || path.is_absolute() { return path.is_file().then(|| path.to_path_buf()); }
    let search = job_env(config, "").into_iter().find(|(k, _)| k == "PATH").map(|(_, v)| v).unwrap_or_default();
    #[cfg(target_os = "windows")]
    let names = [format!("{}.exe", name), format!("{}.cmd", name), name.to_string()];
    #[cfg(not(target_os = "windows"))]
    let names = [name.to_string()];
    std::env::split_paths(&search).flat_map(|dir| names.iter().map(move |n| dir.join(n))).find(|p| p.is_file())
}

/// Komut yoluna karar: bulunamazsa ayardaki ad olduğu gibi denenir (başlatma hatası anlaşılır kalır).
pub fn executable(configured: &str, default_name: &str, config: &Config) -> PathBuf {
    find_executable(configured, default_name, config)
        .unwrap_or_else(|| PathBuf::from(if configured.trim().is_empty() { default_name } else { configured.trim() }))
}

/// Ajan ortamı: Codex ile aynı izin listesi (token, API anahtarı, SSH soketi, Claude değişkenleri geçmez) ve CLI'ye
/// özgü gizli olmayan birkaç anahtar.
pub(crate) fn set_cli_env(command: &mut Command, config: &Config, issue_id: &str, extra: &[&str]) {
    command.env_clear();
    for (key, value) in std::env::vars_os() {
        let Some(k) = key.to_str() else { continue };
        if agent_env_key_allowed(k, true) && k != "CODEX_HOME" {
            if let Some((_, clean)) = inherited_agent_env([(key.clone(), value.clone())], true).into_iter().next() { command.env(&key, clean); }
        } else if !crate::agent::process::is_secret_env_key(k) && extra.contains(&k) { command.env(&key, value); }
    }
    for (key, value) in job_env(config, issue_id) {
        if key.starts_with("CLAUDE") { continue; }
        command.env(key, value);
    }
}

/// Ek argümanlar ayardan gelir; çekirdek akışı bozan bayraklar (çıktı biçimi, onay kipi, oturum) eklenmez.
pub(crate) fn extra_args(extra: &[String], reserved: &[&str]) -> Vec<String> {
    extra.iter().map(|a| a.trim().to_string()).filter(|a| !a.is_empty())
        .filter(|a| !reserved.iter().any(|r| a == r || a.starts_with(&format!("{}=", r)))).collect()
}

/// Şema zorlamayan CLI için istem: Slipway kuralları, araç sınırları ve raporun son mesajda çitli JSON olarak verilmesi.
pub(crate) fn prompt(run: &AgentRun, name: &str) -> String {
    let schema = run.schema.map(|s| format!(" Son yanıtını şu JSON şemasına uyan tek bir nesneyle bitir ve onu ```json çitinin içine yaz; çitten sonra metin yazma. Şema: {}", s))
        .unwrap_or_default();
    format!("{}\n\n{} NOTU: Tek ajan olarak çalış; alt ajan başlatma. Metindeki Bash/Read/Edit araç adlarını kendi kabuk ve dosya araçlarınla uygula. Her komutu ön planda bitir; &/nohup/arka plan kullanma. Ev/kök/sistem dizinlerini tarama. Müşteri verisine erişme. Gizli belgeleri ve .env/credential/anahtar dosyalarını okuma veya rapora taşıma. Git yazma işlemleri, doğrudan docker/docker-compose/colima/lima, sudo, rm -rf, curl/wget/ssh/scp ve bağımlılık kurulumu yasak. Test için yalnız görevdeki bash pytest.sh/visual.sh sarmalayıcılarını kullan.{}",
        run.prompt, name, schema)
}

/// Rapor: son mesaj tümüyle JSON nesnesiyse o, değilse son çitli JSON (Claude yolundaki `rules::last_fenced_json`).
pub(crate) fn structured_from_text(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text.trim()).ok().filter(Value::is_object).or_else(|| rules::last_fenced_json(text))
}

/// Kodlama turunda süre: ayardaki CLI süre sınırı turun kendi sınırından kısaysa o.
pub(crate) fn effective_timeout(run: &AgentRun, minutes: u64) -> Duration {
    if minutes == 0 { run.timeout } else { run.timeout.min(Duration::from_secs(minutes * 60)) }
}

/// Sağlayıcı API'lerinin kota ve hız sınırı metinleri (Gemini RESOURCE_EXHAUSTED, HTTP 429, OpenAI insufficient_quota).
pub(crate) fn provider_limit(error: &str) -> bool {
    let lower = error.to_lowercase();
    const MARKERS: &[&str] = &["resource_exhausted", "quota exceeded", "exceeded your current quota", "insufficient_quota", "too many requests",
        "rate limit", "rate_limit", "ratelimit"];
    rules::is_usage_limit_error(error) || MARKERS.iter().any(|m| lower.contains(m))
        || regex::Regex::new(r"\b429\b").expect("sabit desen").is_match(&lower)
}

fn limit_error(spec: &CliSpec, error: String) -> String {
    if (spec.is_limit)(&error) && !rules::is_usage_limit_error(&error) { format!("{} usage limit: {}", spec.name, error) } else { error }
}

pub(crate) async fn run_jsonl<P: StreamParser>(spec: CliSpec, config: &Config, worktree: &Path, run: &mut AgentRun, cancel: &AtomicBool,
    log: &mut (dyn FnMut(String) + Send), on_session: &mut (dyn FnMut(&str) + Send)) -> Result<AgentOutcome, String> {
    let mut command = Command::new(&spec.program);
    command.current_dir(worktree).args(&spec.args);
    set_cli_env(&mut command, config, &run.issue_id, spec.env_extra);
    for (key, value) in &spec.env { command.env(key, value); }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|e| format!("{} başlatılamadı: {}", spec.name, e))?;
    let mut tree = ProcessTree::new(child.id().map(|id| id as i32).unwrap_or(0));
    tree.snapshot().await;
    let stdin = child.stdin.take();
    let input = spec.stdin.clone();
    let input_task = tokio::spawn(async move {
        if let Some(mut stdin) = stdin { stdin.write_all(input.as_bytes()).await?; stdin.shutdown().await?; }
        Ok::<(), std::io::Error>(())
    });
    let mut stdout = BufReader::new(child.stdout.take().ok_or(format!("{} çıktısı alınamadı.", spec.name))?);
    let stderr = child.stderr.take().ok_or(format!("{} hata çıktısı alınamadı.", spec.name))?;
    let mut stderr_task = tokio::spawn(async move {
        let mut content = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut content).await;
        content
    });
    let mut buffer: Vec<u8> = Vec::new();
    let started = std::time::Instant::now();
    let mut stream = P::default();
    let mut result_at: Option<std::time::Instant> = None;
    let mut root_exit_at: Option<std::time::Instant> = None;
    let ended = loop {
        if cancel.load(Ordering::SeqCst) { break Err(format!("{} durduruldu.", spec.name)); }
        if started.elapsed() > spec.timeout {
            let waiting = stream.running_command().is_some_and(|cmd| rules::is_test_wait_call("Bash", cmd));
            break Err(format!("{} {} dakika içinde bitmedi ({}){}.", spec.name, spec.timeout.as_secs() / 60, run.label,
                if waiting { format!("; {}", rules::TEST_WAIT_TIMEOUT_MARK) } else { String::new() }));
        }
        if result_at.is_some_and(|t| t.elapsed() > Duration::from_secs(30)) || root_exit_at.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) { break Ok(()); }
        if tree.last_snapshot.elapsed() > SNAPSHOT_EVERY {
            if let Some(rows) = tree.snapshot().await {
                if root_exit_at.is_none() && tree.root_exited(&rows) { root_exit_at = Some(std::time::Instant::now()); }
            }
        }
        match timeout(Duration::from_millis(250), stdout.read_until(b'\n', &mut buffer)).await {
            Ok(Ok(0)) if buffer.is_empty() => break Ok(()),
            Ok(Ok(_)) => {
                let line = crate::codex::decode_line(&std::mem::take(&mut buffer));
                let previous = stream.session_id().map(str::to_string);
                if let Some(summary) = stream.event(&line) { log(summary); }
                if stream.session_id().map(str::to_string) != previous {
                    if let Some(id) = stream.session_id() {
                        let tagged = format!("{}{}", spec.session_prefix, id);
                        run.session = SessionMode::Resume(tagged.clone());
                        on_session(&tagged);
                        log(format!("{} oturumu: {}", spec.name, id));
                    }
                }
                if (stream.finished() || stream.error().is_some()) && result_at.is_none() { result_at = Some(std::time::Instant::now()); }
            }
            Ok(Err(error)) => break Err(error.to_string()),
            Err(_) => {}
        }
    };
    let extra = tree.close(&mut child).await;
    if extra > 0 { log(format!("{}'dan kalan {} süreç grubu kapatıldı.", spec.name, extra)); }
    let exit = timeout(Duration::from_secs(10), child.wait()).await.ok().and_then(|r| r.ok());
    input_task.abort();
    if run.tools == ToolProfile::Coding { teardown_claude_stack(config, worktree, &mut |line| log(line)).await; }
    let errors = timeout(Duration::from_secs(5), &mut stderr_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    stderr_task.abort();
    ended?;
    let code = exit.and_then(|s| s.code());
    if !stream.completed() || code.is_some_and(|c| c != 0) {
        let code = code.map(|c| format!(" (çıkış kodu {})", c)).unwrap_or_default();
        return Err(limit_error(&spec, format!("{} başarısız{}: {} {}", spec.name, code, stream.error().unwrap_or_default(), errors.trim().chars().take(1200).collect::<String>())));
    }
    let mut outcome = stream.outcome();
    if outcome.text.trim().is_empty() { return Err(format!("{} sonuç üretmedi: {:?}", spec.name, exit)); }
    if outcome.structured.is_none() { outcome.structured = structured_from_text(&outcome.text); }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fenced_or_plain_json_becomes_structured_report() {
        assert_eq!(structured_from_text("{\"a\":1}").unwrap()["a"], 1);
        assert_eq!(structured_from_text("bitti\n```json\n{\"a\":2}\n```").unwrap()["a"], 2);
        assert!(structured_from_text("rapor yok").is_none());
        assert!(structured_from_text("[1,2]").is_none());
    }

    #[test]
    fn provider_quota_texts_are_usage_limits_but_context_limits_are_not() {
        for text in ["RESOURCE_EXHAUSTED: Quota exceeded for quota metric", "status 429 Too Many Requests", "Rate limit reached for gpt", "insufficient_quota"] {
            assert!(provider_limit(text), "{}", text);
        }
        for text in ["context window limit reached", "connection reset", "port 14290 busy"] { assert!(!provider_limit(text), "{}", text); }
    }

    #[test]
    fn reserved_extra_args_are_dropped() {
        let extra = ["--sandbox".to_string(), " ".into(), "--output-format=json".into(), "--yolo".into(), "--debug".into()];
        assert_eq!(extra_args(&extra, &["--output-format", "--yolo"]), ["--sandbox", "--debug"]);
    }

    #[test]
    fn executable_lookup_uses_path_and_rejects_missing_absolute() {
        let config = Config::default();
        assert!(find_executable("/definitely/missing/gemini", "gemini", &config).is_none());
        assert!(find_executable("slipway-missing-cli-xyz", "x", &config).is_none());
        #[cfg(unix)]
        assert!(find_executable("", "sh", &config).is_some(), "PATH'teki sh bulunur");
    }

    #[test]
    fn timeout_setting_only_shortens_the_run() {
        let run = AgentRun { label: "t".into(), issue_id: String::new(), prompt: String::new(), session: SessionMode::New("x".into()), max_turns: 1,
            timeout: Duration::from_secs(600), tools: ToolProfile::Coding, schema: None };
        assert_eq!(effective_timeout(&run, 0), Duration::from_secs(600));
        assert_eq!(effective_timeout(&run, 5), Duration::from_secs(300));
        assert_eq!(effective_timeout(&run, 60), Duration::from_secs(600));
    }

    #[test]
    fn prompt_asks_for_fenced_schema_json_and_keeps_rules() {
        let run = AgentRun { label: "t".into(), issue_id: String::new(), prompt: "görev".into(), session: SessionMode::New("x".into()), max_turns: 1,
            timeout: Duration::from_secs(1), tools: ToolProfile::Coding, schema: Some(crate::prompts::REPORT_SCHEMA) };
        let text = prompt(&run, "GEMINI");
        assert!(text.starts_with("görev"));
        for rule in ["```json", "Şema:", "alt ajan başlatma", "Müşteri verisine erişme", "pytest.sh"] { assert!(text.contains(rule), "{}", rule); }
        assert!(!prompt(&AgentRun { schema: None, ..run }, "X").contains("Şema:"));
    }
}
