//! Codex exec: JSONL olayları, strict çıktı sözleşmesi ve ortak süreç temizliği.
use crate::model::ClaudeUsage;
use crate::rules::parse_codex_rate_limits;
use crate::{agent::{CODEX_SESSION_PREFIX, process::{set_agent_env, teardown_claude_stack, ProcessTree, SNAPSHOT_EVERY}, AgentOutcome, AgentRun, SessionMode, ToolProfile}, model::Config, rules::{is_test_wait_call, TEST_WAIT_TIMEOUT_MARK}};
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}, process::Stdio, sync::atomic::{AtomicBool, Ordering}};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, process::Command, time::{timeout, Duration}};

pub fn codex_executable(configured: &str) -> PathBuf {
    if configured != "codex" && !configured.trim().is_empty() { return PathBuf::from(configured); }
    let home = crate::platform::home_dir();
    #[cfg(not(target_os = "windows"))]
    let candidates = [home.map(|p| p.join(".local/bin/codex")), Some(PathBuf::from("/opt/homebrew/bin/codex")), Some(PathBuf::from("/usr/local/bin/codex"))];
    #[cfg(target_os = "windows")]
    let candidates = [home.map(|p| p.join(".local/bin/codex.exe")), std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("npm/codex.cmd")), None];
    candidates.into_iter().flatten().find(|p| p.is_file()).unwrap_or_else(|| PathBuf::from("codex"))
}

/// OpenAI strict nesnelerinde her özellik required olmalı. Eski opsiyoneller nullable
/// olur; Slipway'in alan adları, enum'ları ve rapor anlamı aynen kalır.
pub fn strict_schema(mut schema: Value) -> Value {
    fn visit(value: &mut Value) {
        match value {
            Value::Object(object) => {
                if let Some(Value::Object(properties)) = object.get("properties") {
                    let keys: Vec<Value> = properties.keys().cloned().map(Value::String).collect();
                    let required = object.get("required").and_then(Value::as_array).cloned().unwrap_or_default();
                    if let Some(Value::Object(properties)) = object.get_mut("properties") {
                        for (key, property) in properties {
                            if !required.contains(&Value::String(key.clone())) {
                                if let Some(kind) = property.get_mut("type") {
                                    if let Some(name) = kind.as_str() { *kind = serde_json::json!([name, "null"]); }
                                    else if let Some(kinds) = kind.as_array_mut() {
                                        if !kinds.contains(&Value::String("null".into())) { kinds.push("null".into()); }
                                    }
                                }
                            }
                        }
                    }
                    object.insert("required".into(), Value::Array(keys));
                    object.insert("additionalProperties".into(), false.into());
                }
                for child in object.values_mut() { visit(child); }
            }
            Value::Array(items) => { for item in items { visit(item); } }
            _ => {}
        }
    }
    visit(&mut schema);
    schema
}

/// Kontrol betiklerinin worktree dışında yazdığı tek yer: `<worktree kökü>/.<önek>-checks` (varsayılan
/// `.slipway-checks`; görsel çıktı, npm önbelleği, kilitler, günlükler). pytest.sh geçici klasörünü /tmp'de açar; o Codex
/// sandbox'ında zaten yazılabilir.
pub fn checks_state_dir(config: &Config) -> Option<PathBuf> {
    (!config.workspace.workspace_root.trim().is_empty()).then(|| config.checks_work_dir())
}

/// Kodlama/düzeltme koşusu dosya yazmak zorundadır; ayarda `read-only` seçilmişse bile workspace-write kullanılır.
/// Dönen ikinci değer düşürmenin olup olmadığıdır (günlüğe yazılır).
pub fn effective_sandbox(run: &AgentRun, config: &Config) -> Result<(&'static str, bool), String> {
    if !matches!(config.agent.backends.codex.sandbox.as_str(), "workspace-write" | "read-only") { return Err("Codex sandbox read-only veya workspace-write olmalı.".into()); }
    if run.tools == ToolProfile::ReadOnly { return Ok(("read-only", false)); }
    Ok(("workspace-write", config.agent.backends.codex.sandbox == "read-only"))
}

pub fn codex_args(run: &AgentRun, config: &Config, worktree: &Path, schema: Option<&Path>, output: &Path) -> Result<Vec<String>, String> {
    let (sandbox, _) = effective_sandbox(run, config)?;
    let readonly = run.tools == ToolProfile::ReadOnly;
    let mut args = vec!["exec".into(), "--ignore-user-config".into(), "--sandbox".into(), sandbox.into(), "-C".into(), worktree.to_string_lossy().into_owned()];
    // Betikler zaten okunabilir. --add-dir betiklere ya da kardeş worktree'lere yazma izni vermek için kullanılmaz:
    // yalnız ortak kökteki .<önek>-checks yazılabilir.
    if sandbox == "workspace-write" {
        if let Some(dir) = checks_state_dir(config) { args.extend(["--add-dir".into(), dir.to_string_lossy().into_owned()]); }
    }
    args.extend(["-c".into(), format!("sandbox_workspace_write.network_access={}", sandbox == "workspace-write"),
        "-c".into(), "approval_policy=\"never\"".into(), "-c".into(), "features.multi_agent=false".into(),
        "-c".into(), "web_search=\"disabled\"".into()]);
    // -C, --sandbox ve --add-dir resume alt komutunda yoktur; parent exec'te kalırlar.
    if let SessionMode::Resume(id) = &run.session {
        args.extend(["resume".into(), id.strip_prefix(CODEX_SESSION_PREFIX).unwrap_or(id).into()]);
    }
    let model = if readonly { &config.agent.backends.codex.review_model } else { &config.agent.backends.codex.model };
    args.extend(["--skip-git-repo-check".into(), "-m".into(), model.clone(), "-c".into(),
        format!("model_reasoning_effort={}", serde_json::to_string(&config.agent.backends.codex.effort).map_err(|e| e.to_string())?), "--json".into()]);
    if let Some(schema) = schema { args.extend(["--output-schema".into(), schema.to_string_lossy().into_owned()]); }
    args.extend(["-o".into(), output.to_string_lossy().into_owned(), "-".into()]);
    Ok(args)
}

/// Komut yasağı Codex'te yalnız istemdedir. codex-cli 0.169'da `prefix_rule(..., decision="forbidden")` kuralları var
/// ama yalnız `$CODEX_HOME/rules` (kullanıcının kendi Codex'ini de kısıtlar) ve güvenilen projenin `.codex/rules`'ından
/// (güven `--trust` ile ~/.codex/config.toml'a yazılır, `-c projects...` ile verilmez) okunur; koşu başına dosya verme
/// seçeneği yok. Asıl sınır sandbox: yazma worktree + .<önek>-checks + /tmp ile sınırlı, ortamda token yok.
pub fn codex_prompt(run: &AgentRun) -> String {
    let tools = if run.tools == ToolProfile::ReadOnly {
        "Salt okuma: dosyaları değiştirme, test veya yazan komut çalıştırma. Yalnız dosya okuma/arama ve git diff/status/log/show kullan."
    } else {
        "Git yazma işlemleri, doğrudan docker/docker-compose/colima/lima, sudo, rm -rf, curl/wget/ssh/scp ve bağımlılık kurulumu yasak. Test için yalnız görevdeki bash pytest.sh/visual.sh sarmalayıcılarını kullan."
    };
    format!("{}\n\nCODEX NOTU: Tek ajan olarak çalış; alt ajan başlatma. Metindeki Bash/Read/Edit araç adlarını kendi shell/dosya araçlarınla uygula. Her komutu ön planda bitir; yield ile dönen komutu aynı oturumda sonuna kadar bekle, &/nohup/arka plan kullanma. Ev/kök/sistem dizinlerini tarama. Müşteri verisine erişme. Gizli belgeleri ve .env/credential/anahtar dosyalarını okuma veya rapora taşıma; yalnız görev için gereken kaynak ve kontrat belgelerini oku. {} Son yanıt yalnız verilen şemadaki JSON olmalı.", run.prompt, tools)
}

#[derive(Default)]
pub struct CodexStream {
    pub outcome: AgentOutcome,
    pub completed: bool,
    pub error: Option<String>,
    /// Başlamış ama bitmemiş komutlar (öğe kimliği, komut); zaman aşımında yalnız hâlâ koşan komut sayılır.
    running: Vec<(String, String)>,
}

impl CodexStream {
    /// Hâlâ koşan son komut (item.started gelmiş, item.completed gelmemiş).
    pub fn running_command(&self) -> Option<&str> { self.running.last().map(|(_, command)| command.as_str()) }

    pub fn event(&mut self, line: &str) -> Option<String> {
        let value: Value = serde_json::from_str(line).ok()?;
        match value["type"].as_str()? {
            "thread.started" => { self.outcome.session_id = value["thread_id"].as_str().map(String::from); None }
            "turn.completed" => {
                self.completed = true;
                self.outcome.num_turns += 1;
                self.outcome.input_tokens += value["usage"]["input_tokens"].as_u64().unwrap_or(0);
                self.outcome.cached_input_tokens += value["usage"]["cached_input_tokens"].as_u64().unwrap_or(0);
                self.outcome.output_tokens += value["usage"]["output_tokens"].as_u64().unwrap_or(0);
                self.outcome.subtype = "success".into();
                Some(format!("Codex token: giriş {} (önbellek {}), çıkış {}; USD maliyeti bildirilmedi.", self.outcome.input_tokens, self.outcome.cached_input_tokens, self.outcome.output_tokens))
            }
            "error" | "turn.failed" => {
                let message = value["message"].as_str().or_else(|| value["error"]["message"].as_str()).unwrap_or("Bilinmeyen Codex hatası");
                self.error = Some(message.into());
                Some(format!("Codex hata: {}", message.chars().take(600).collect::<String>()))
            }
            "item.started" | "item.completed" => {
                let item = &value["item"];
                match item["type"].as_str()? {
                    "command_execution" => {
                        let command = item["command"].as_str().unwrap_or_default();
                        let id = item["id"].as_str().unwrap_or(command).to_string();
                        if value["type"] == "item.started" { self.running.push((id, command.into())); }
                        else { self.running.retain(|(running, _)| *running != id); }
                        if value["type"] == "item.started" { Some(format!("Araç: shell `{}`", command.chars().take(200).collect::<String>())) }
                        else { Some(format!("Araç: shell sonuç {} · {}", item["exit_code"], item["aggregated_output"].as_str().unwrap_or_default().chars().take(400).collect::<String>())) }
                    }
                    "file_change" => Some(format!("Araç: dosya {}", item["changes"].as_array().map(|changes| changes.iter().filter_map(|c| c["path"].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default())),
                    "agent_message" if value["type"] == "item.completed" => {
                        self.outcome.text = item["text"].as_str().unwrap_or_default().into();
                        self.outcome.structured = serde_json::from_str(&self.outcome.text).ok();
                        Some(self.outcome.text.chars().take(600).collect())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// JSONL satırı: geçersiz UTF-8 baytları yerine U+FFFD konur, satır sonu atılır.
pub fn decode_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end_matches(['\n', '\r']).to_string()
}

struct OutputFiles { dir: PathBuf, schema: Option<PathBuf>, last: PathBuf }
impl OutputFiles {
    fn new(schema: Option<&str>) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("slipway-codex-{}", uuid::Uuid::new_v4()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        { use std::os::unix::fs::DirBuilderExt; builder.mode(0o700); }
        builder.create(&dir).map_err(|e| e.to_string())?;
        let mut files = Self { last: dir.join("last.json"), schema: None, dir };
        if let Some(schema) = schema {
            let value = strict_schema(serde_json::from_str(schema).map_err(|e| e.to_string())?);
            let path = files.dir.join("schema.json");
            fs::write(&path, value.to_string()).map_err(|e| e.to_string())?;
            files.schema = Some(path);
        }
        Ok(files)
    }
}
impl Drop for OutputFiles { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.dir); } }

pub async fn run_codex(config: &Config, worktree: &Path, run: &mut AgentRun, cancel: &AtomicBool,
    mut log: impl FnMut(String), mut on_session: impl FnMut(&str)) -> Result<AgentOutcome, String> {
    let files = OutputFiles::new(run.schema)?;
    let (sandbox, lowered) = effective_sandbox(run, config)?;
    if lowered { log("Codex sandbox ayarı read-only; kodlama dosya yazmak zorunda olduğu için bu koşu workspace-write ile sürüyor.".into()); }
    if sandbox == "workspace-write" {
        if let Some(dir) = checks_state_dir(config) { fs::create_dir_all(&dir).map_err(|e| format!("{} açılamadı: {}", dir.display(), e))?; }
    }
    let mut command = Command::new(codex_executable(&config.agent.backends.codex.path));
    command.current_dir(worktree).args(codex_args(run, config, worktree, files.schema.as_deref(), &files.last)?);
    // Temiz ortam: izinli liste + işin ortamı. Tokenlar, SSH_AUTH_SOCK ve Claude değişkenleri geçmez.
    set_agent_env(&mut command, config, &run.issue_id, true);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|e| format!("Codex başlatılamadı: {}", e))?;
    let mut tree = ProcessTree::new(child.id().map(|id| id as i32).unwrap_or(0));
    tree.snapshot().await;
    let stdin = child.stdin.take();
    let prompt = codex_prompt(run);
    let input_task = tokio::spawn(async move {
        if let Some(mut stdin) = stdin { stdin.write_all(prompt.as_bytes()).await?; stdin.shutdown().await?; }
        Ok::<(), std::io::Error>(())
    });
    let mut stdout = BufReader::new(child.stdout.take().ok_or("Codex çıktısı alınamadı.")?);
    // Bayt bazında okunur: tek bir bozuk UTF-8 satırı (komut çıktısı) bütün koşuyu düşürmesin. `read_until` iptalde
    // okuduğunu `buffer`'da bırakır; satır tamamlanınca işlenip temizlenir.
    let mut buffer: Vec<u8> = Vec::new();
    let stderr = child.stderr.take().ok_or("Codex hata çıktısı alınamadı.")?;
    let mut stderr_task = tokio::spawn(async move {
        let mut content = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut content).await;
        content
    });
    let started = std::time::Instant::now();
    let mut stream = CodexStream::default();
    let mut result_at: Option<std::time::Instant> = None;
    let mut root_exit_at: Option<std::time::Instant> = None;
    let ended = loop {
        if cancel.load(Ordering::SeqCst) { break Err("Codex durduruldu.".to_string()); }
        if started.elapsed() > run.timeout {
            let waiting = stream.running_command().is_some_and(|cmd| is_test_wait_call("Bash", cmd));
            break Err(format!("Codex {} dakika içinde bitmedi ({}){}.", run.timeout.as_secs() / 60, run.label,
                if waiting { format!("; {}", TEST_WAIT_TIMEOUT_MARK) } else { String::new() }));
        }
        if result_at.is_some_and(|t| t.elapsed() > Duration::from_secs(30)) || root_exit_at.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) { break Ok(()); }
        if tree.last_snapshot.elapsed() > SNAPSHOT_EVERY {
            if let Some(rows) = tree.snapshot().await {
                if root_exit_at.is_none() && tree.root_exited(&rows) { root_exit_at = Some(std::time::Instant::now()); }
            }
        }
        match timeout(Duration::from_millis(250), stdout.read_until(b'\n', &mut buffer)).await {
            // 0: dosya sonu; önceki (zaman aşımıyla kesilmiş) okumadan kalan yarım satır yoksa bitti.
            Ok(Ok(0)) if buffer.is_empty() => break Ok(()),
            Ok(Ok(_)) => {
                let line = decode_line(&std::mem::take(&mut buffer));
                let previous = stream.outcome.session_id.clone();
                if let Some(summary) = stream.event(&line) { log(summary); }
                if stream.outcome.session_id != previous {
                    if let Some(id) = &stream.outcome.session_id {
                        let tagged = format!("{}{}", CODEX_SESSION_PREFIX, id);
                        run.session = SessionMode::Resume(tagged.clone());
                        on_session(&tagged);
                        log(format!("Codex oturumu: {}", id));
                    }
                }
                if stream.completed && result_at.is_none() { result_at = Some(std::time::Instant::now()); }
            }
            Ok(Err(error)) => break Err(error.to_string()),
            Err(_) => {}
        }
    };
    let extra = tree.close(&mut child).await;
    if extra > 0 { log(format!("Codex'ten kalan {} süreç grubu kapatıldı.", extra)); }
    let exit = timeout(Duration::from_secs(10), child.wait()).await.ok().and_then(|r| r.ok());
    input_task.abort();
    if run.tools == ToolProfile::Coding { teardown_claude_stack(config, worktree, &mut log).await; }
    let errors = timeout(Duration::from_secs(5), &mut stderr_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    stderr_task.abort();
    ended?;
    if !stream.completed {
        return Err(format!("Codex başarısız: {} {}", stream.error.unwrap_or_default(), errors.chars().take(1200).collect::<String>()));
    }
    // Son mesaj dosyası esastır; tamamlanmış JSONL mesajı dosya yoksa güvenilir yedektir.
    if let Ok(text) = fs::read_to_string(&files.last) {
        if !text.trim().is_empty() { stream.outcome.structured = serde_json::from_str(text.trim()).ok(); stream.outcome.text = text; }
    }
    if stream.outcome.text.trim().is_empty() { return Err(format!("Codex sonuç üretmedi: {:?}", exit)); }
    Ok(stream.outcome)
}

pub struct CodexBackend;
impl crate::agent::AgentBackend for CodexBackend {
    fn id(&self) -> crate::agent::BackendId { crate::agent::BackendId::Codex }
    fn name(&self) -> &'static str { "Codex" }
    fn session_prefix(&self) -> &'static str { CODEX_SESSION_PREFIX }
    fn capabilities(&self) -> crate::agent::AgentCapabilities { crate::agent::AgentCapabilities::default() }
    fn run<'a>(&'a self, context: crate::agent::RunContext<'a>) -> crate::agent::BackendFuture<'a, Result<crate::agent::AgentOutcome, String>> {
        Box::pin(async move {
            let crate::agent::RunContext { config, worktree, run, cancel, log, on_session } = context;
            run_codex(config, worktree, run, cancel, log, on_session).await
        })
    }
    fn usage<'a>(&'a self, _client: &'a reqwest::Client, _config: &'a Config) -> crate::agent::BackendFuture<'a, Result<ClaudeUsage, String>> {
        Box::pin(async { Ok(latest_codex_usage()) })
    }
}

/// Codex günlükleri yalnız okunur; tüm oturum ağacı yerine son 7 günün klasörleri taranır.
fn latest_codex_usage() -> ClaudeUsage {
    let home = std::env::var_os("CODEX_HOME").map(PathBuf::from)
        .or_else(|| crate::platform::home_dir().map(|home| home.join(".codex")));
    home.and_then(|home| codex_usage_from_sessions(&home.join("sessions"), chrono::Local::now().date_naive()))
        .unwrap_or_else(|| ClaudeUsage { error: Some("Codex kullanım bilgisi henüz yok".into()), ..Default::default() })
}

pub(crate) fn codex_usage_from_sessions(sessions: &Path, today: chrono::NaiveDate) -> Option<ClaudeUsage> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL_BYTES: u64 = 512 * 1024;
    let mut files = Vec::new();
    for days in 0..7 {
        let day = today - chrono::Duration::days(days);
        let dir = sessions.join(day.format("%Y/%m/%d").to_string());
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") { continue; }
            let Ok(metadata) = entry.metadata() else { continue };
            if !metadata.is_file() { continue; }
            if let Ok(modified) = metadata.modified() { files.push((modified, path)); }
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, path) in files.into_iter().take(5) {
        let Ok(mut file) = fs::File::open(path) else { continue };
        let Ok(metadata) = file.metadata() else { continue };
        let offset = metadata.len().saturating_sub(TAIL_BYTES);
        if file.seek(SeekFrom::Start(offset.saturating_sub(1))).is_err() { continue; }
        let mut tail = Vec::new();
        if file.take(TAIL_BYTES + u64::from(offset > 0)).read_to_end(&mut tail).is_err() { continue; }
        // Kesilen ilk satırın ortasında UTF-8 veya JSON başlayabilir; tam satırdan sürdür.
        let start = if offset > 0 {
            match tail.iter().position(|&byte| byte == b'\n') { Some(index) => index + 1, None => continue }
        } else { 0 };
        if let Some(usage) = parse_codex_rate_limits(&String::from_utf8_lossy(&tail[start..])) { return Some(usage); }
    }
    None
}


#[cfg(test)]
use crate::agent::AgentRun as ClaudeRun;

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> ClaudeRun {
        ClaudeRun { label: "coding".into(), issue_id: "ABC-1".into(), prompt: "task".into(), session: SessionMode::New("local-uuid".into()), max_turns: 20, timeout: Duration::from_secs(5), tools: ToolProfile::Coding, schema: Some(crate::prompts::REPORT_SCHEMA) }
    }
    /// Ürün kodu yolu `Path::join` ile kurar; Windows'ta ayırıcı `\` olur.
    fn checks(root: &str) -> String { Path::new(root).join(".slipway-checks").to_string_lossy().into_owned() }
    fn option(args: &[String], key: &str) -> Option<String> {
        args.windows(2).find(|w| w[0] == key).map(|w| w[1].clone())
    }

    #[test]
    fn coding_args_pin_model_effort_paths_and_sandbox_without_bypass() {
        let config = { let mut c = Config::default(); c.workspace.workspace_root = "/worktrees with spaces".into(); c.workspace.check_script = "/scripts/check.sh".into(); c.agent.backends.claude.orchestrate = true; c };
        let args = codex_args(&run(), &config, Path::new("/worktrees with spaces/ABC-1"), Some(Path::new("/tmp/schema.json")), Path::new("/tmp/out.json")).unwrap();
        assert_eq!(args[0], "exec");
        assert_eq!(option(&args, "-C").as_deref(), Some("/worktrees with spaces/ABC-1"));
        assert_eq!(option(&args, "--add-dir").as_deref(), Some(checks("/worktrees with spaces").as_str()));
        assert_eq!(args.iter().filter(|a| *a == "--add-dir").count(), 1, "kök ve kardeş worktree'ler yazılabilir olmamalı");
        assert_eq!(option(&args, "--output-schema").as_deref(), Some("/tmp/schema.json"));
        assert_eq!(option(&args, "-o").as_deref(), Some("/tmp/out.json"));
        assert_eq!(option(&args, "-m").as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(option(&args, "--sandbox").as_deref(), Some("workspace-write"));
        for expected in ["model_reasoning_effort=\"high\"", "sandbox_workspace_write.network_access=true", "approval_policy=\"never\"", "features.multi_agent=false", "--json", "--skip-git-repo-check", "--ignore-user-config"] { assert!(args.iter().any(|a| a == expected), "{}", expected); }
        for forbidden in ["--dangerously-bypass-approvals-and-sandbox", "danger-full-access", "--ephemeral", "--agents", "--resume", "--session-id", "/scripts"] { assert!(!args.iter().any(|a| a == forbidden)); }
        assert_eq!(args.last().unwrap(), "-");
    }

    #[test]
    fn resume_keeps_parent_only_flags_before_subcommand_and_uses_real_id() {
        let run = ClaudeRun { session: SessionMode::Resume("codex:real-thread".into()), ..run() };
        let args = codex_args(&run, &{ let mut c = Config::default(); c.workspace.workspace_root = "/w".into(); c }, Path::new("/w/job"), None, Path::new("/tmp/out")).unwrap();
        let index = args.iter().position(|a| a == "resume").unwrap();
        assert_eq!(args[index + 1], "real-thread");
        for flag in ["-C", "--sandbox", "--add-dir"] { assert!(args.iter().position(|a| a == flag).unwrap() < index); }
        for flag in ["--json", "-o", "-m"] { assert!(args.iter().position(|a| a == flag).unwrap() > index); }
        assert!(!args.iter().any(|a| a == "--output-schema"));
    }

    #[test]
    fn read_only_review_and_advice_cannot_get_workspace_write() {
        let run = ClaudeRun { tools: ToolProfile::ReadOnly, ..run() };
        let args = codex_args(&run, &{ let mut c = Config::default(); c.workspace.workspace_root = "/w".into(); c }, Path::new("/w/job"), None, Path::new("/tmp/out")).unwrap();
        assert_eq!(option(&args, "-m").as_deref(), Some("gpt-6-astra"));
        assert_eq!(option(&args, "--sandbox").as_deref(), Some("read-only"));
        assert!(args.iter().any(|a| a == "sandbox_workspace_write.network_access=false"));
        assert!(!args.iter().any(|a| a == "--add-dir"));
        for invalid in ["danger-full-access", "typo"] {
            assert!(codex_args(&run, &{ let mut c = Config::default(); c.agent.backends.codex.sandbox = invalid.into(); c }, Path::new("."), None, Path::new("/tmp/out")).is_err());
        }
    }

    #[test]
    fn add_dir_is_only_checks_state_and_needs_workspace_root() {
        let args = codex_args(&run(), &{ let mut c = Config::default(); c.workspace.workspace_root = "/w/".into(); c }, Path::new("/w/job"), None, Path::new("/tmp/out")).unwrap();
        assert_eq!(option(&args, "--add-dir").as_deref(), Some(checks("/w").as_str()));
        assert!(!args.iter().any(|a| a == "/w" || a == "/w/"));
        let args = codex_args(&run(), &Config::default(), Path::new("/w/job"), None, Path::new("/tmp/out")).unwrap();
        assert!(!args.iter().any(|a| a == "--add-dir"));
        assert_eq!(checks_state_dir(&{ let mut c = Config::default(); c.workspace.workspace_root = "  ".into(); c }), None);
    }

    #[test]
    fn read_only_setting_cannot_starve_coding_runs() {
        let config = { let mut c = Config::default(); c.agent.backends.codex.sandbox = "read-only".into(); c.workspace.workspace_root = "/w".into(); c };
        assert_eq!(effective_sandbox(&run(), &config).unwrap(), ("workspace-write", true));
        let args = codex_args(&run(), &config, Path::new("/w/job"), None, Path::new("/tmp/out")).unwrap();
        assert_eq!(option(&args, "--sandbox").as_deref(), Some("workspace-write"));
        assert_eq!(option(&args, "--add-dir").as_deref(), Some(checks("/w").as_str()));
        assert_eq!(effective_sandbox(&run(), &Config::default()).unwrap(), ("workspace-write", false));
        let review = ClaudeRun { tools: ToolProfile::ReadOnly, ..run() };
        assert_eq!(effective_sandbox(&review, &config).unwrap(), ("read-only", false));
    }

    #[test]
    fn invalid_utf8_is_decoded_lossily_and_line_end_dropped() {
        assert_eq!(decode_line(b"{\"a\":1}\r\n"), "{\"a\":1}");
        let line = decode_line(b"{\"type\":\"item.completed\",\"item\":{\"type\":\"command_execution\",\"command\":\"cat x\",\"exit_code\":0,\"aggregated_output\":\"ab\xff\xfecd\"}}\n");
        assert!(line.contains("ab\u{FFFD}\u{FFFD}cd"));
        let mut stream = CodexStream::default();
        assert!(stream.event(&line).unwrap().contains("ab\u{FFFD}\u{FFFD}cd"));
    }

    #[test]
    fn running_command_is_only_a_started_and_unfinished_one() {
        let mut stream = CodexStream::default();
        let started = |id: &str, cmd: &str| format!(r#"{{"type":"item.started","item":{{"id":"{}","type":"command_execution","command":"{}"}}}}"#, id, cmd);
        let done = |id: &str, cmd: &str| format!(r#"{{"type":"item.completed","item":{{"id":"{}","type":"command_execution","command":"{}","exit_code":0,"aggregated_output":""}}}}"#, id, cmd);
        assert_eq!(stream.running_command(), None);
        stream.event(&started("1", "bash /checks/pytest.sh . tests/unit"));
        assert_eq!(stream.running_command(), Some("bash /checks/pytest.sh . tests/unit"));
        stream.event(&done("1", "bash /checks/pytest.sh . tests/unit"));
        assert_eq!(stream.running_command(), None, "biten test komutu zaman aşımında test beklemesi sayılmaz");
        stream.event(&started("2", "rg foo"));
        stream.event(&started("3", "sleep 1"));
        stream.event(&done("3", "sleep 1"));
        assert_eq!(stream.running_command(), Some("rg foo"));
    }

    #[test]
    fn all_slipway_schemas_are_strict_without_losing_contract_fields() {
        fn check(value: &Value) {
            match value {
                Value::Object(object) => {
                    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
                        assert_eq!(object["additionalProperties"], false);
                        assert_eq!(object["required"].as_array().unwrap().len(), properties.len());
                        for key in properties.keys() { assert!(object["required"].as_array().unwrap().contains(&Value::String(key.clone()))); }
                    }
                    for child in object.values() { check(child); }
                }
                Value::Array(items) => { for item in items { check(item); } }
                _ => {}
            }
        }
        for schema in [crate::prompts::REPORT_SCHEMA, crate::prompts::REVIEW_SCHEMA, crate::prompts::ADVICE_SCHEMA, crate::prompts::ANSWER_SCHEMA] {
            let original: Value = serde_json::from_str(schema).unwrap();
            let strict = strict_schema(original.clone());
            check(&strict);
            assert_eq!(original["properties"].as_object().unwrap().keys().collect::<Vec<_>>(), strict["properties"].as_object().unwrap().keys().collect::<Vec<_>>());
        }
        let report = strict_schema(serde_json::from_str(crate::prompts::REPORT_SCHEMA).unwrap());
        assert_eq!(report["properties"]["status"]["enum"], serde_json::json!(["done", "blocked", "needs_clarification", "split"]));
        assert!(report["properties"]["rule_evidence"]["type"].as_array().unwrap().contains(&Value::String("null".into())));
    }

    #[test]
    fn actual_cli_smoke_parses_session_structured_output_tokens_and_shell_events() {
        let mut stream = CodexStream::default();
        let logs: Vec<_> = include_str!("../tests/fixtures/codex-smoke.jsonl").lines().filter_map(|line| stream.event(line)).collect();
        assert_eq!(stream.outcome.session_id.as_deref(), Some("01a1f2fa-026f-7183-9fbe-463ded24728b"));
        assert_eq!(stream.outcome.structured, Some(serde_json::json!({"ok": true, "summary": "smoke"})));
        assert_eq!(stream.outcome.input_tokens, 31461);
        assert_eq!(stream.outcome.cached_input_tokens, 15616);
        assert_eq!(stream.outcome.output_tokens, 64);
        assert_eq!(stream.outcome.cost_usd, 0.0);
        assert_eq!(stream.outcome.num_turns, 1);
        assert!(stream.completed && stream.error.is_none());
        assert!(logs.iter().any(|l| l.starts_with("Araç: shell") && l.contains("ls . .")));
        assert!(logs.iter().any(|l| l.starts_with("Codex token:")));
    }

    #[test]
    fn actual_resume_returns_same_thread_and_a_valid_slipway_report() {
        let mut stream = CodexStream::default();
        for line in include_str!("../tests/fixtures/codex-resume.jsonl").lines() { stream.event(line); }
        assert!(stream.completed);
        assert_eq!(stream.outcome.session_id.as_deref(), Some("01a1f2fa-026f-7183-9fbe-463ded24728b"));
        let report = crate::rules::extract_report(stream.outcome.structured.as_ref(), &stream.outcome.text).unwrap();
        assert_eq!(report.status, "blocked");
        assert_eq!(report.blocked_reason.as_deref(), Some("smoke only"));
    }

    #[test]
    fn file_changes_failures_and_unknown_events_are_handled() {
        let mut stream = CodexStream::default();
        assert!(stream.event("not json").is_none());
        assert!(stream.event(r#"{"type":"future.event"}"#).is_none());
        let log = stream.event(r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"path":"src/test.rs","kind":"update"}]}}"#).unwrap();
        assert_eq!(log, "Araç: dosya src/test.rs");
        stream.event(r#"{"type":"turn.failed","error":{"message":"rate limit exceeded"}}"#);
        assert!(!stream.completed);
        assert_eq!(stream.error.as_deref(), Some("rate limit exceeded"));
    }

    #[test]
    fn codex_preserves_single_agent_rules_and_split_guard() {
        let issue = crate::model::Issue { id: "ABC-1".into(), summary: "test".into(), description: "task".into(), ..Default::default() };
        let run = ClaudeRun { prompt: crate::prompts::coding(&issue, "branch", "main", "/checks", None, None, 1500), ..run() };
        let prompt = codex_prompt(&run);
        assert!(prompt.starts_with(&run.prompt));
        for rule in ["1500 satırı", "RAPOR SÖZLEŞMESİ", "Arka plan YOK", "Kabul ölçütü", "Müşteri verisine erişme", "Gizli belgeleri", "shell/dosya", "alt ajan başlatma"] { assert!(prompt.contains(rule), "{}", rule); }
        assert!(!prompt.contains("slipway-orchestrator"));
    }

    #[test]
    fn temporary_schema_is_private_unique_and_removed() {
        let files = OutputFiles::new(Some(crate::prompts::REVIEW_SCHEMA)).unwrap();
        let other = OutputFiles::new(None).unwrap();
        assert_ne!(files.dir, other.dir);
        assert!(files.schema.as_ref().unwrap().is_file());
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; assert_eq!(fs::metadata(&files.dir).unwrap().permissions().mode() & 0o777, 0o700); }
        let path = files.dir.clone(); drop(files); assert!(!path.exists());
    }

    #[cfg(unix)]
    fn fake_cli(files: &OutputFiles, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = files.dir.join("fake-codex");
        fs::write(&path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_run_keeps_thread_for_retry_before_returning_error() {
        let files = OutputFiles::new(None).unwrap();
        let path = fake_cli(&files, "cat >/dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"early-id\"}' '{\"type\":\"turn.failed\",\"error\":{\"message\":\"connection reset by peer\"}}'\nexit 1");
        let config = { let mut c = Config::default(); c.agent.backend = "codex".into(); c.agent.backends.codex.path = path; c };
        let mut run = ClaudeRun { tools: ToolProfile::ReadOnly, ..run() };
        let mut observed = Vec::new();
        let result = crate::agent::run_agent(&config, &files.dir, &mut run, &AtomicBool::new(false), |_| {}, |id| observed.push(id.to_string()), &std::sync::Mutex::new(None)).await;
        assert!(result.unwrap_err().contains("connection reset by peer"));
        assert_eq!(observed, ["codex:early-id"]);
        assert!(matches!(run.session, SessionMode::Resume(ref id) if id == "codex:early-id"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_reads_last_file_and_stdin_without_claude_environment() {
        let files = OutputFiles::new(None).unwrap();
        let path = fake_cli(&files, "if env | /usr/bin/grep '^CLAUDE' >/dev/null; then exit 9; fi\nwhile [ \"$#\" -gt 0 ]; do if [ \"$1\" = '-o' ]; then shift; out=$1; fi; shift; done\ncat >/dev/null\nprintf '%s' '{\"answer\":\"from file\"}' > \"$out\"\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"success-id\"}' '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}'");
        let config = { let mut c = Config::default(); c.agent.backends.codex.path = path; c };
        let mut run = ClaudeRun { tools: ToolProfile::ReadOnly, ..run() };
        let outcome = run_codex(&config, &files.dir, &mut run, &AtomicBool::new(false), |_| {}, |_| {}).await.unwrap();
        assert_eq!(outcome.structured.unwrap()["answer"], "from file");
        assert_eq!(outcome.input_tokens, 5);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bad_utf8_line_does_not_abort_run_and_env_is_allowlisted() {
        let files = OutputFiles::new(None).unwrap();
        let envfile = files.dir.join("env.txt");
        let path = fake_cli(&files, &format!("/usr/bin/env > '{}'\ncat >/dev/null\nprintf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"utf-id\"}}'\nprintf '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\",\"command\":\"cat bin\",\"exit_code\":0,\"aggregated_output\":\"\\377\\376\"}}}}\\n'\nprintf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"answer\\\":\\\"ok\\\"}}\"}}}}' '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'", envfile.display()));
        let root = files.dir.join("root");
        let config = { let mut c = Config::default(); c.agent.backends.codex.path = path; c.workspace.workspace_root = root.to_string_lossy().into_owned(); c };
        let mut run = ClaudeRun { schema: None, ..run() };
        let mut logs = Vec::new();
        let outcome = run_codex(&config, &files.dir, &mut run, &AtomicBool::new(false), |l| logs.push(l), |_| {}).await.unwrap();
        assert_eq!(outcome.structured.unwrap()["answer"], "ok");
        assert!(logs.iter().any(|l| l.contains('\u{FFFD}')), "{:?}", logs);
        assert!(root.join(".slipway-checks").is_dir(), "yazılabilir kontrol klasörü önceden açılır");
        let env = fs::read_to_string(&envfile).unwrap();
        for key in env.lines().filter_map(|l| l.split_once('=').map(|(k, _)| k)).filter(|k| !matches!(*k, "PWD" | "SHLVL" | "OLDPWD" | "_")) {
            assert!(crate::claude::agent_env_key_allowed(key, true) || crate::claude::job_env(&config, "ABC-1").iter().any(|(k, _)| k == key && !k.starts_with("CLAUDE")), "{} sızdı", key);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_cancel_close_only_the_spawned_process() {
        for cancel_run in [false, true] {
            let files = OutputFiles::new(None).unwrap();
            let path = fake_cli(&files, "cat >/dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"pending-id\"}' '{\"type\":\"item.started\",\"item\":{\"type\":\"command_execution\",\"command\":\"bash /checks/pytest.sh . tests/unit\"}}'\nexec /bin/sleep 30");
            let config = { let mut c = Config::default(); c.agent.backends.codex.path = path; c };
            let cancel = AtomicBool::new(false);
            let mut run = ClaudeRun { tools: ToolProfile::ReadOnly, timeout: Duration::from_millis(600), ..run() };
            let error = run_codex(&config, &files.dir, &mut run, &cancel, |_| {}, |_| {
                if cancel_run { cancel.store(true, Ordering::SeqCst); }
            }).await.unwrap_err();
            if cancel_run { assert!(error.contains("durduruldu")); }
            else { assert!(crate::rules::is_test_wait_timeout(&error), "{}", error); }
            assert!(matches!(run.session, SessionMode::Resume(ref id) if id == "codex:pending-id"));
        }
    }
}
