//! Claude Code CLI çağrısı: argümanlar, akış çıktısı, sonuç ayrıştırma.

use crate::agent::{AgentOutcome, AgentRun};
use crate::model::{ClaudeUsage, Config};
use crate::rules::{self, broad_scan_denies, claude_oauth_token, is_test_wait_call, parse_claude_usage, TEST_WAIT_TIMEOUT_MARK};
#[cfg(all(test, unix))]
use crate::rules::ProcRow;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::{timeout, Duration};
#[cfg(all(test, unix))]
use tokio::time::sleep;

// Eski çağıranlar ve değişmeden kalan testler için uyumluluk dışa aktarımları.
#[allow(unused_imports)]
pub use crate::agent::{AgentOutcome as ClaudeOutcome, AgentRun as ClaudeRun, SessionMode, ToolProfile};
#[allow(unused_imports)]
pub use crate::agent::process::{agent_env_key_allowed, inherited_agent_env, job_env, visual_env_path};
pub(crate) use crate::agent::process::set_script_env;
use crate::agent::process::{set_agent_env, teardown_claude_stack, ProcessTree, SNAPSHOT_EVERY};
#[cfg(all(test, unix))]
use crate::agent::process::{ps_rows, TERM_GRACE};

pub const DENY_LIST: &[&str] = &[
    "Bash(git commit:*)", "Bash(git push:*)", "Bash(git stash:*)", "Bash(git checkout:*)", "Bash(git switch:*)",
    "Bash(git reset:*)", "Bash(git rebase:*)", "Bash(git merge:*)", "Bash(git restore:*)", "Bash(git clean:*)",
    "Bash(git worktree:*)", "Bash(git branch:*)", "Bash(git tag:*)", "Bash(git remote:*)", "Bash(git pull:*)",
    "Bash(git fetch:*)", "Bash(git am:*)", "Bash(git apply:*)", "Bash(git cherry-pick:*)", "Bash(git revert:*)",
    "Bash(git config:*)", "Bash(git update-ref:*)", "Bash(git symbolic-ref:*)",
    "Bash(rm -rf:*)", "Bash(sudo:*)", "Bash(curl:*)", "Bash(wget:*)", "Bash(ssh:*)", "Bash(scp:*)",
    "Bash(docker:*)", "Bash(docker-compose:*)", "Bash(npm install:*)", "Bash(npm i:*)", "Bash(npm ci:*)",
    "Bash(npm exec:*)", "Bash(npm publish:*)", "Bash(pip install:*)", "Bash(pip3 install:*)", "Bash(brew:*)",
    "Bash(nvm:*)",
    // Önek eşleşmesi araya giren seçenekle aşılıyordu (ör. `npm --prefix frontend ci`); bağımlılığı Slipway hazırlar.
    // Tam kelime: `npm run test -- circle.test.ts` gibi komutlar takılmasın.
    "Bash(npm * ci)", "Bash(npm * ci *)", "Bash(npm * install)", "Bash(npm * install *)", "Bash(npm * i)", "Bash(npm * i *)",
    "Bash(yarn:*)", "Bash(pnpm:*)", "Bash(python -m pip *)", "Bash(python3 -m pip *)", "Bash(uv pip *)", "Bash(uv add *)",
    "WebFetch", "WebSearch", "Task", "NotebookEdit",
];

pub const READONLY_TOOLS: &[&str] = &[
    "Read", "Glob", "Grep", "Bash(git diff:*)", "Bash(git status:*)", "Bash(git log:*)", "Bash(git show:*)",
    "Bash(rg:*)", "Bash(ls:*)", "Bash(cat:*)", "Bash(head:*)", "Bash(tail:*)", "Bash(wc:*)", "Bash(grep:*)",
];

/// Yalnız Claude oturumuna verilen ortam. Arka plan işleri kapalı: yönetici alt ajanları arka planda
/// başlatıp turunu bitirdi, `-p` koşusu raporu ajanlar bitmeden aldı ve iş `blocked` döndü (45 USD, 3 tur); önceki
/// turda arka planda tekrar tekrar koşan ölçümler 90 dakikalık sınırı doldurdu. Değişken Bash'in ve Agent'ın
/// `run_in_background` seçeneğini ve uzun komutun kendiliğinden arkaya alınmasını kapatır. Arkaya alma kalkınca uzun
/// test koşusu 2 dakikalık varsayılan Bash süresinde kesilmesin diye ön plan süresi uzatılır; üst sınır oturumun
/// süre sınırından kısa kalır.
pub const SESSION_ENV: &[(&str, &str)] = &[
    ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1"),
    ("BASH_DEFAULT_TIMEOUT_MS", "900000"),
    ("BASH_MAX_TIMEOUT_MS", "1800000"),
];

pub const ORCHESTRATOR: &str = "slipway-orchestrator";

/// Yönetici düzeninin ajanları (`--agents`). Yöneticinin araçlarında Edit/Write/Bash YOK: ajan tanımındaki
/// `Bash(git diff:*)` gibi desen kısıtı uygulanmıyor, yönetici o izinle dosya yazabilir.
/// Bu yüzden diff ve testleri de doğrulayıcı alt ajan koşar.
pub fn orchestration_agents(config: &Config) -> Value {
    let coder_tools = ["Read", "Edit", "MultiEdit", "Write", "Glob", "Grep", "Bash"];
    serde_json::json!({
        ORCHESTRATOR: {
            "description": format!("{} kodlama yöneticisi: işi böler, alt ajanlara verir, sonucu denetler ve raporu yazar. Kod yazmaz.", config.profile().product),
            "prompt": crate::prompts::role_prompt(config.profile(), "orchestrator"),
            "model": config.agent.backends.claude.orchestrator_model.trim(),
            "tools": ["Read", "Glob", "Grep", "Agent", "TodoWrite", "StructuredOutput"],
        },
        "implementer": {
            "description": "Orta-yüksek zorluk: çok dosyalı uygulama, gerçek hata ayıklama, kırmızı kanıt üretme. Gevşek brif yeter: amaç, bağlam, kısıtlar, bitti tanımı.",
            "prompt": crate::prompts::role_prompt(config.profile(), "implementer"),
            "model": config.agent.backends.claude.implementer_model.trim(),
            "tools": coder_tools,
        },
        "helper": {
            "description": "Basit-orta: kapsamı belli düzenleme, kalıp kopyalama, arama, okuyup özetleme. Sıkı brif: dosyalar, adımlar, çıktı biçimi, dokunulmayacaklar.",
            "prompt": crate::prompts::role_prompt(config.profile(), "helper"),
            "model": config.agent.backends.claude.helper_model.trim(),
            "tools": coder_tools,
        },
        "verifier": {
            "description": "Doğrulama: testleri ve tip/lint denetimlerini koşar, `git diff`/`git status` çıkarır, çıktıyı aynen raporlar. Kod değiştirmez.",
            "prompt": crate::prompts::role_prompt(config.profile(), "verifier"),
            "model": config.agent.backends.claude.helper_model.trim(),
            "tools": ["Read", "Glob", "Grep", "Bash"],
        },
    })
}

pub fn claude_executable(configured: &str) -> PathBuf {
    if configured != "claude" && !configured.trim().is_empty() { return PathBuf::from(configured); }
    #[cfg(target_os = "windows")]
    let candidates = [
        std::env::var_os("APPDATA").map(|home| PathBuf::from(home).join("npm/claude.cmd")),
        std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".local/bin/claude.exe")),
    ];
    #[cfg(not(target_os = "windows"))]
    let candidates = [
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin/claude")),
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude/local/claude")),
    ];
    candidates.into_iter().flatten().find(|path| path.exists()).unwrap_or_else(|| PathBuf::from("claude"))
}

fn home_dir() -> String { crate::platform::home_string() }

pub fn claude_args(run: &AgentRun, config: &Config) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    match run.tools {
        ToolProfile::Coding => {
            args.push("--allowedTools".into());
            for tool in ["Read", "Edit", "MultiEdit", "Write", "Glob", "Grep", "Bash"] { args.push(tool.into()); }
            if config.agent.backends.claude.orchestrate { args.push("Agent".into()); }
            args.push("--disallowedTools".into());
            // Yönetici düzeninde alt ajan aracı (Agent, eski adı Task) açık kalır; yasak liste alt ajanlara da uygulanır.
            for tool in DENY_LIST.iter().filter(|t| !(config.agent.backends.claude.orchestrate && **t == "Task")) { args.push((*tool).into()); }
            args.extend(config.profile().deny_extra.iter().cloned());
            // Kök/ev taraması macOS izin pencereleri açar (ör. `find / ...`); kalıplar `rules::broad_scan_denies`.
            args.extend(broad_scan_denies(&home_dir()));
            if config.agent.backends.claude.orchestrate {
                args.extend(["--agent".into(), ORCHESTRATOR.into(), "--agents".into(), orchestration_agents(config).to_string()]);
            }
        }
        ToolProfile::ReadOnly => {
            args.push("--allowedTools".into());
            for tool in READONLY_TOOLS { args.push((*tool).into()); }
            // `Bash(ls:*)`, `Bash(rg:*)` izni `ls -R /`, `rg x ~` taramasını da açardı; yasak izinden önce gelir.
            args.push("--disallowedTools".into());
            args.extend(broad_scan_denies(&home_dir()));
        }
    }
    args.extend(["--permission-mode".into(), "dontAsk".into()]);
    args.extend(["--setting-sources".into(), "project".into()]);
    args.extend(["--max-turns".into(), run.max_turns.to_string()]);
    if config.agent.backends.claude.max_budget_usd > 0.0 {
        args.extend(["--max-budget-usd".into(), format!("{:.2}", config.agent.backends.claude.max_budget_usd)]);
    }
    // Model boşken CLI varsayılanı kullanılıyordu ve işten işe değişti (bir işte Opus, ötekinde Fable).
    let review = config.agent.backends.claude.review_model.trim();
    let model = if run.tools == ToolProfile::ReadOnly && !review.is_empty() { review } else { config.agent.backends.claude.model.trim() };
    // Yönetici düzeninde ana oturumun modeli ajan tanımından gelir; `--model` onu ezmesin.
    let orchestrated = config.agent.backends.claude.orchestrate && run.tools == ToolProfile::Coding;
    if !model.is_empty() && !orchestrated {
        args.extend(["--model".into(), model.into()]);
    }
    args.extend(["--output-format".into(), "stream-json".into(), "--verbose".into()]);
    if let Some(schema) = run.schema {
        args.extend(["--json-schema".into(), schema.into()]);
    }
    match &run.session {
        SessionMode::New(id) => args.extend(["--session-id".into(), id.clone()]),
        SessionMode::Resume(id) => args.extend(["--resume".into(), id.clone()]),
    }
    args.extend(["-p".into(), run.prompt.clone()]);
    args
}

/// stream-json satırından kısa log özeti.
pub fn claude_summary(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    let kind = value["type"].as_str()?;
    if kind == "result" {
        let text = value["result"].as_str().unwrap_or_default();
        let subtype = value["subtype"].as_str().unwrap_or_default();
        let short: String = text.chars().take(400).collect();
        return Some(if subtype == "success" { format!("Sonuç: {}", short) } else { format!("Sonuç ({}): {}", subtype, short) });
    }
    if kind == "assistant" {
        let blocks = value["message"]["content"].as_array()?;
        let mut parts = Vec::new();
        for block in blocks {
            match block["type"].as_str().unwrap_or_default() {
                "text" => parts.push(block["text"].as_str().unwrap_or_default().to_string()),
                "tool_use" => {
                    let name = block["name"].as_str().unwrap_or("?");
                    if name == "Bash" {
                        let cmd: String = block["input"]["command"].as_str().unwrap_or_default().chars().take(120).collect();
                        parts.push(format!("Araç: Bash `{}`", cmd));
                    } else {
                        let target = block["input"]["file_path"].as_str().or(block["input"]["pattern"].as_str()).unwrap_or_default();
                        parts.push(if target.is_empty() { format!("Araç: {}", name) } else { format!("Araç: {} {}", name, target) });
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() { return Some(parts.join(" · ")); }
    }
    None
}

pub fn parse_result_line(line: &str) -> Option<AgentOutcome> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value["type"].as_str()? != "result" { return None; }
    Some(AgentOutcome {
        structured: value.get("structured_output").filter(|v| !v.is_null()).cloned(),
        text: value["result"].as_str().unwrap_or_default().to_string(),
        is_error: value["is_error"].as_bool().unwrap_or(false),
        subtype: value["subtype"].as_str().unwrap_or_default().to_string(),
        num_turns: value["num_turns"].as_u64().unwrap_or_default(),
        cost_usd: value["total_cost_usd"].as_f64().unwrap_or_default(),
        ..AgentOutcome::default()
    })
}

/// Hata olarak dönen sonuç mu? Tur sınırı (`error_max_turns`) hata sayılmaz: çağıran
/// tur/maliyeti ölçüme yazar ve kendi mesajıyla durur.
pub fn is_fatal_result(result: &AgentOutcome) -> bool {
    result.is_error && result.structured.is_none() && result.subtype != "error_max_turns"
}

/// Hata mesajı: sonuç metni ve stderr birlikte. "No conversation found" gibi nedenler yalnız stderr'e yazılır;
/// sonuç metni boşken yerine konan özet satırı ("Sonuç (…): ") nedeni gizliyor, oturum yenileme hiç tetiklenmiyordu.
pub fn fatal_message(subtype: &str, text: &str, stderr: &str) -> String {
    let text = text.trim();
    let text = if text.starts_with("Sonuç") && text.ends_with(':') { "" } else { text };
    let stderr: String = stderr.trim().chars().take(600).collect();
    let body: String = match (text.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{} | stderr: {}", text.chars().take(600).collect::<String>(), stderr),
        (false, true) => text.chars().take(600).collect(),
        _ => stderr,
    };
    format!("Claude Code hata bildirdi ({}): {}", subtype, body)
}

/// stream-json satırındaki araç çağrıları: (araç adı, Bash komutu).
pub fn tool_calls(line: &str) -> Vec<(String, String)> {
    let Ok(value) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    if value["type"].as_str() != Some("assistant") { return Vec::new(); }
    value["message"]["content"].as_array().map(|blocks| blocks.iter().filter(|b| b["type"] == "tool_use").map(|b| (
        b["name"].as_str().unwrap_or_default().to_string(), b["input"]["command"].as_str().unwrap_or_default().to_string(),
    )).collect()).unwrap_or_default()
}

/// Claude'u worktree içinde koşar; her anlamlı satırı `log` ile bildirir. Hangi yoldan biterse bitsin (sonuç, zaman
/// aşımı, iptal, hata) Claude'un süreç ağacı kapatılır, kodlama koşusundan sonra test yığını kaldırılır.
pub async fn run_claude(
    config: &Config, worktree: &Path, run: &AgentRun, cancel: &AtomicBool,
    mut log: impl FnMut(String),
) -> Result<AgentOutcome, String> {
    let mut command = Command::new(claude_executable(&config.agent.backends.claude.path));
    command.current_dir(worktree).args(claude_args(run, config));
    // Temiz ortam: CLAUDECODE/CLAUDE_CODE_ENTRYPOINT ve tokenlar zaten geçmez (`agent_env_key_allowed`).
    set_agent_env(&mut command, config, &run.issue_id, false);
    for (key, value) in SESSION_ENV { command.env(key, value); }
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    // Kendi süreç grubu: kapanışta Claude'un grubu Slipway'inkinden ayrı öldürülebilsin.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|e| format!("Claude Code başlatılamadı: {}", e))?;
    let mut tree = ProcessTree::new(child.id().map(|p| p as i32).unwrap_or(0));
    tree.snapshot().await;
    let stdout = child.stdout.take().ok_or("Claude çıktısı alınamadı.")?;
    let stderr = child.stderr.take().ok_or("Claude hata çıktısı alınamadı.")?;
    let mut lines = BufReader::new(stdout).lines();
    let stderr_task = tokio::spawn(async move {
        let mut content = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut content).await;
        content
    });
    let started = std::time::Instant::now();
    let mut outcome: Option<AgentOutcome> = None;
    let mut last_text = String::new();
    let mut last_tool: Option<(String, String)> = None;
    // Sonuç satırı geldikten sonra CLI arka planda bıraktığı test kabuğu yüzünden kapanmayabilir (ör. rapordan
    // sonra 9+ dk boşta kaldı, iş ilerlemedi). Sonuçtan 30 sn sonra süreç kapatılır; sonuç zaten alınmıştır.
    let mut result_at: Option<std::time::Instant> = None;
    // Claude çıktı ama arka planda kalan süreç çıktı borusunu açık tutuyor: 5 sn sonra okuma bırakılır.
    let mut root_exit_at: Option<std::time::Instant> = None;
    let ended: Result<(), String> = loop {
        if cancel.load(Ordering::SeqCst) { break Err("Claude durduruldu.".into()); }
        if result_at.is_some_and(|t| t.elapsed() > Duration::from_secs(30)) {
            log("Claude sonucu verdi ama kapanmadı; süreç kapatıldı.".into());
            break Ok(());
        }
        if started.elapsed() > run.timeout {
            let waiting = last_tool.as_ref().is_some_and(|(tool, command)| is_test_wait_call(tool, command));
            let mark = if waiting { format!("; {}", TEST_WAIT_TIMEOUT_MARK) } else { String::new() };
            break Err(format!("Claude {} dakika içinde bitmedi ({}){}.", run.timeout.as_secs() / 60, run.label, mark));
        }
        if root_exit_at.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) {
            log("Claude kapandı ama arka planda kalan süreç çıktıyı açık tutuyor; kapatılıyor.".into());
            break Ok(());
        }
        if tree.last_snapshot.elapsed() > SNAPSHOT_EVERY {
            if let Some(rows) = tree.snapshot().await {
                if root_exit_at.is_none() && tree.root_exited(&rows) { root_exit_at = Some(std::time::Instant::now()); }
            }
        }
        match timeout(Duration::from_millis(250), lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                if let Some(result) = parse_result_line(&line) { outcome = Some(result); result_at = Some(std::time::Instant::now()); }
                if let Some(call) = tool_calls(&line).pop() { last_tool = Some(call); }
                if let Some(summary) = claude_summary(&line) {
                    if !summary.starts_with("Araç:") { last_text = summary.clone(); }
                    log(summary);
                }
            }
            Ok(Ok(None)) => break Ok(()),
            Ok(Err(error)) => break Err(error.to_string()),
            Err(_) => {}
        }
    };
    let extra = tree.close(&mut child).await;
    if extra > 0 { log(format!("Claude'dan arka planda kalan {} süreç grubu kapatıldı.", extra)); }
    let exit = timeout(Duration::from_secs(10), child.wait()).await.ok().and_then(|r| r.ok());
    if run.tools == ToolProfile::Coding { teardown_claude_stack(config, worktree, &mut log).await; }
    ended?;
    // Arka planda kalan kabuk stderr'i açık tutabilir; okuma beklemesi sınırlı.
    let errors = timeout(Duration::from_secs(5), stderr_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    match outcome {
        Some(mut result) => {
            if result.text.is_empty() { result.text = last_text; }
            if is_fatal_result(&result) {
                return Err(fatal_message(&result.subtype, &result.text, &errors));
            }
            Ok(result)
        }
        None => {
            if !exit.is_some_and(|e| e.success()) {
                return Err(format!("Claude Code başarısız: {}", errors.chars().take(600).collect::<String>()));
            }
            Err("Claude sonuç satırı üretmedi.".into())
        }
    }
}

pub struct ClaudeBackend;
impl crate::agent::AgentBackend for ClaudeBackend {
    fn id(&self) -> crate::agent::BackendId { crate::agent::BackendId::Claude }
    fn name(&self) -> &'static str { "Claude" }
    fn session_prefix(&self) -> &'static str { "" }
    fn capabilities(&self) -> crate::agent::AgentCapabilities { crate::agent::AgentCapabilities { reports_cost: true, ..Default::default() } }
    fn run<'a>(&'a self, context: crate::agent::RunContext<'a>) -> crate::agent::BackendFuture<'a, Result<crate::agent::AgentOutcome, String>> {
        Box::pin(async move {
            let crate::agent::RunContext { config, worktree, run, cancel, log, on_session } = context;
            if let SessionMode::New(id) = &run.session { on_session(id); }
            run_claude(config, worktree, run, cancel, log).await
        })
    }
    fn usage<'a>(&'a self, client: &'a reqwest::Client, config: &'a Config) -> crate::agent::BackendFuture<'a, Result<ClaudeUsage, String>> {
        Box::pin(fetch_claude_usage(client, config))
    }
}

/// Ayardaki Claude oturum klasörünün anahtar zinciri kaydı (Claude Code yolu SHA-256 ile adlandırır). Yalnız macOS.
#[cfg(target_os = "macos")]
async fn claude_keychain_service(config: &Config) -> String {
    let home = home_dir();
    let Some(dir) = rules::claude_config_dir(&config.agent.backends.claude.config_dir, &home) else { return rules::claude_keychain_service(None) };
    let mut command = Command::new("shasum");
    command.args(["-a", "256"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    let Ok(mut child) = command.spawn() else { return rules::claude_keychain_service(None) };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(dir.as_bytes()).await;
    }
    let hash = child.wait_with_output().await.ok().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    rules::claude_keychain_service(Some(hash.as_str()).filter(|h| h.trim().len() >= 8))
}

/// Claude Code oturum anahtarını içeren JSON. macOS'ta anahtar zinciri (`security`), kayıt yoksa Claude Code'un yedek
/// dosyası; Linux ve Windows'ta `<oturum klasörü>/.credentials.json`. Hiçbiri yoksa "kullanım bilgisi yok".
async fn claude_credentials_json(config: &Config) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let service = claude_keychain_service(config).await;
        if let Ok(output) = Command::new("security").args(["find-generic-password", "-s", &service, "-w"]).output().await {
            if output.status.success() { return Ok(String::from_utf8_lossy(&output.stdout).to_string()); }
        }
    }
    let home = home_dir();
    let dir = rules::claude_config_dir(&config.agent.backends.claude.config_dir, &home);
    let file = crate::platform::claude_credentials_file(dir.as_deref(), Path::new(&home));
    std::fs::read_to_string(&file).map_err(|_| "Kullanım bilgisi yok: Claude Code oturumu bulunamadı".to_string())
}

async fn fetch_claude_usage(client: &reqwest::Client, config: &Config) -> Result<ClaudeUsage, String> {
    let credentials = claude_credentials_json(config).await?;
    let token = claude_oauth_token(&credentials).ok_or("Claude Code oturum anahtarı okunamadı")?;
    let response = client.get("https://api.anthropic.com/api/oauth/usage").bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20").send().await.map_err(|e| format!("Kullanım alınamadı: {}", e))?;
    if response.status().as_u16() == 401 { return Err("Claude oturumu yenilenmeli".into()); }
    if !response.status().is_success() { return Err(format!("Kullanım alınamadı (HTTP {})", response.status().as_u16())); }
    let value: Value = response.json().await.map_err(|e| e.to_string())?;
    Ok(parse_claude_usage(&value))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_args_contain_deny_list_and_schema() {
        let config = Config::default();
        let run = ClaudeRun { label: "coding".into(), issue_id: "ABC-1".into(), prompt: "p".into(), session: SessionMode::New("s".into()),
            max_turns: 7, timeout: Duration::from_secs(1), tools: ToolProfile::Coding, schema: Some("{}") };
        let args = claude_args(&run, &config);
        assert!(args.contains(&"--disallowedTools".to_string()));
        assert!(args.contains(&"Bash(git push:*)".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "--json-schema" && w[1] == "{}"));
        assert!(args.windows(2).any(|w| w[0] == "--max-turns" && w[1] == "7"));
        assert!(args.windows(2).any(|w| w[0] == "--session-id" && w[1] == "s"));
        assert!(!args.contains(&"--add-dir".to_string()));
        let ro = ClaudeRun { tools: ToolProfile::ReadOnly, session: SessionMode::Resume("r".into()), ..run };
        let args = claude_args(&ro, &config);
        assert!(!args.contains(&"Edit".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "--resume" && w[1] == "r"));
    }

    #[test]
    fn root_and_home_scans_are_denied_for_every_profile() {
        let config = Config::default();
        let run = ClaudeRun { label: "coding".into(), issue_id: "ABC-1".into(), prompt: "p".into(), session: SessionMode::New("s".into()),
            max_turns: 7, timeout: Duration::from_secs(1), tools: ToolProfile::Coding, schema: Some("{}") };
        let denied = |args: Vec<String>| -> Vec<String> {
            args.iter().skip_while(|a| *a != "--disallowedTools").skip(1).take_while(|a| !a.starts_with("--")).cloned().collect()
        };
        let coding = denied(claude_args(&run, &config));
        assert!(coding.contains(&"Bash(git push:*)".to_string()));
        let incident = "find / -type d -name slowapi -path \"*site-packages*\"";
        assert!(crate::rules::denied_by(incident, &coding).is_some(), "ABC-815 komutu yasak");
        assert!(crate::rules::denied_by("cd backend && mdfind slowapi", &coding).is_some());
        assert_eq!(crate::rules::denied_by("find . -name '*.py'", &coding), None);
        let ro = ClaudeRun { tools: ToolProfile::ReadOnly, ..run };
        let readonly = denied(claude_args(&ro, &config));
        assert!(crate::rules::denied_by("ls -R /", &readonly).is_some());
        assert!(crate::rules::denied_by("rg slowapi ~", &readonly).is_some());
    }

    #[test]
    fn orchestrated_coding_keeps_the_main_loop_away_from_code() {
        let config = { let mut c = Config::default(); c.project_profile = crate::profile::ProjectProfile::sample(); c.agent.backends.claude.orchestrate = true; c.agent.backends.claude.model = "claude-opus-5-5".into(); c };
        let run = ClaudeRun { label: "coding".into(), issue_id: "ABC-1".into(), prompt: "p".into(), session: SessionMode::New("s".into()),
            max_turns: 7, timeout: Duration::from_secs(1), tools: ToolProfile::Coding, schema: Some("{}") };
        let args = claude_args(&run, &config);
        assert!(args.windows(2).any(|w| w[0] == "--agent" && w[1] == ORCHESTRATOR));
        assert!(!args.contains(&"--model".to_string()), "ana oturumun modeli ajan tanımından gelir");
        assert!(args.contains(&"Agent".to_string()) && !args.contains(&"Task".to_string()));
        assert!(args.contains(&"Bash(git push:*)".to_string()), "yasak liste alt ajanlara da uygulanır");
        let agents = orchestration_agents(&config);
        let tools = |name: &str| agents[name]["tools"].as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect::<Vec<_>>();
        for forbidden in ["Edit", "MultiEdit", "Write", "Bash", "NotebookEdit"] {
            assert!(!tools(ORCHESTRATOR).iter().any(|t| t.starts_with(forbidden)), "yönetici {} almamalı", forbidden);
        }
        assert!(tools(ORCHESTRATOR).contains(&"StructuredOutput".to_string()), "rapor şeması için gerekli");
        assert!(tools("implementer").contains(&"Edit".to_string()) && !tools("verifier").contains(&"Edit".to_string()));
        assert_eq!(agents[ORCHESTRATOR]["model"], "claude-fable-5-2");
        assert_eq!(agents["implementer"]["model"], "claude-opus-5-5");
        let review = ClaudeRun { tools: ToolProfile::ReadOnly, ..run };
        assert!(!claude_args(&review, &config).contains(&"--agent".to_string()), "inceleme koşusu tek ajan kalır");
        for name in [ORCHESTRATOR, "implementer", "helper", "verifier"] {
            assert!(agents[name]["prompt"].as_str().unwrap().contains("`run_in_background` ile çağırma"), "{} arka plan yasağını görmeli", name);
        }
    }

    #[test]
    fn agent_env_keeps_allowlist_and_drops_tokens_and_ssh_agent() {
        let vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = ["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "CI",
            "SLIPWAY_VISUAL_OUT", "A11Y_USER", "A11Y_PASSWORD", "DOCKER_HOST", "DOCKER_CONFIG", "CODEX_HOME", "CLAUDE_CONFIG_DIR",
            "GITLAB_TOKEN", "YOUTRACK_TOKEN", "OPENROUTER_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "SLIPWAY_GITLAB_TOKEN",
            "SSH_AUTH_SOCK", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "AWS_SECRET_ACCESS_KEY", "GH_TOKEN", "NPM_TOKEN", "EDITOR", "PWD", "XPC_SERVICE_NAME"]
            .iter().map(|k| (std::ffi::OsString::from(k), std::ffi::OsString::from("v"))).collect();
        let keys = |codex: bool| inherited_agent_env(vars.clone(), codex).into_iter().map(|(k, _)| k.into_string().unwrap()).collect::<Vec<_>>();
        for codex in [false, true] {
            let kept = keys(codex);
            for key in ["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "CI", "SLIPWAY_VISUAL_OUT", "DOCKER_HOST", "DOCKER_CONFIG"] {
                assert!(kept.contains(&key.to_string()), "{} kalmalı (codex={})", key, codex);
            }
            for key in ["GITLAB_TOKEN", "YOUTRACK_TOKEN", "OPENROUTER_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "SLIPWAY_GITLAB_TOKEN",
                "A11Y_USER", "A11Y_PASSWORD", "SSH_AUTH_SOCK", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "AWS_SECRET_ACCESS_KEY", "GH_TOKEN", "NPM_TOKEN", "EDITOR", "PWD", "XPC_SERVICE_NAME"] {
                assert!(!kept.contains(&key.to_string()), "{} düşmeli (codex={})", key, codex);
            }
        }
        assert!(keys(true).contains(&"CODEX_HOME".to_string()) && !keys(false).contains(&"CODEX_HOME".to_string()));
        assert!(keys(false).contains(&"CLAUDE_CONFIG_DIR".to_string()) && !keys(true).contains(&"CLAUDE_CONFIG_DIR".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_process_gets_no_tokens_from_app_environment() {
        use std::os::unix::fs::PermissionsExt;
        // Süreç ortamını değiştirmeden: sahte claude kendi ortamını dosyaya yazar, ana süreçte olan PATH/HOME geçer.
        let dir = std::env::temp_dir().join(format!("slipway-claude-env-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("env.txt");
        let fake = dir.join("fake-claude");
        std::fs::write(&fake, format!("#!/bin/sh\n/usr/bin/env > '{}'\n", out.display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = { let mut c = Config::default(); c.agent.backends.claude.path = fake.to_string_lossy().into_owned(); c };
        let run = ClaudeRun { label: "t".into(), issue_id: "ABC-1".into(), prompt: "p".into(), session: SessionMode::New("s".into()),
            max_turns: 1, timeout: Duration::from_secs(5), tools: ToolProfile::ReadOnly, schema: None };
        let _ = run_claude(&config, &dir, &run, &AtomicBool::new(false), |_| {}).await;
        let env = std::fs::read_to_string(&out).unwrap();
        let keys: Vec<&str> = env.lines().filter_map(|l| l.split_once('=').map(|(k, _)| k)).collect();
        assert!(keys.contains(&"PATH") && keys.contains(&"CLAUDE_CODE_DISABLE_BACKGROUND_TASKS") && keys.contains(&"CI"));
        // PWD/SHLVL/OLDPWD/_ kabuğun kendisinin koyduklarıdır.
        for key in keys.iter().filter(|k| !matches!(**k, "PWD" | "SHLVL" | "OLDPWD" | "_")) { assert!(agent_env_key_allowed(key, false) || job_env(&config, "ABC-1").iter().any(|(k, _)| k == key) || SESSION_ENV.iter().any(|(k, _)| k == key), "{} sızdı", key); }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn script_env_is_allowlisted_and_keeps_job_values() {
        let mut command = Command::new("/usr/bin/env");
        set_script_env(&mut command, &{ let mut c = Config::default(); c.workspace.workspace_root = "/w".into(); c }, "ABC-1");
        command.env("SLIPWAY_ISSUE", "ABC-1");
        let out = String::from_utf8(command.output().await.unwrap().stdout).unwrap();
        let keys: Vec<&str> = out.lines().filter_map(|l| l.split_once('=').map(|(k, _)| k)).collect();
        for key in ["PATH", "CI", "SLIPWAY_VISUAL_OUT", "SLIPWAY_ISSUE"] { assert!(keys.contains(&key), "{}", key); }
        for key in &keys {
            assert!(!key.contains("TOKEN") && !key.contains("API_KEY") && *key != "SSH_AUTH_SOCK" && *key != "CODEX_HOME" && *key != "CLAUDECODE", "{}", key);
            assert!(agent_env_key_allowed(key, true) || job_env(&Config::default(), "").iter().any(|(k, _)| k == key) || *key == "SLIPWAY_VISUAL_OUT", "{} sızdı", key);
        }
    }

    #[test]
    fn session_env_disables_background_and_keeps_foreground_room() {
        let get = |key: &str| SESSION_ENV.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        assert_eq!(get("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS"), Some("1"));
        let default_ms: u64 = get("BASH_DEFAULT_TIMEOUT_MS").unwrap().parse().unwrap();
        let max_ms: u64 = get("BASH_MAX_TIMEOUT_MS").unwrap().parse().unwrap();
        assert!(default_ms >= 10 * 60_000, "uzun test koşusu varsayılan sürede kesilmemeli");
        assert!(default_ms <= max_ms && max_ms <= 30 * 60_000, "tek komut oturum sınırını yememeli");
        assert!(SESSION_ENV.iter().all(|(k, _)| !job_env(&Config::default(), "").iter().any(|(j, _)| j == k)), "kontrol betiklerine sızmaz");
    }

    #[test]
    fn coding_and_review_runs_use_their_own_model() {
        let config = { let mut c = Config::default(); c.agent.backends.claude.model = "claude-opus-5-5".into(); c.agent.backends.claude.review_model = "claude-fable-5-2".into(); c };
        let run = ClaudeRun { label: "coding".into(), issue_id: "ABC-1".into(), prompt: "p".into(), session: SessionMode::New("s".into()),
            max_turns: 7, timeout: Duration::from_secs(1), tools: ToolProfile::Coding, schema: None };
        let model = |args: Vec<String>| args.windows(2).find(|w| w[0] == "--model").map(|w| w[1].clone());
        assert_eq!(model(claude_args(&run, &config)).as_deref(), Some("claude-opus-5-5"));
        let review = ClaudeRun { tools: ToolProfile::ReadOnly, ..run };
        assert_eq!(model(claude_args(&review, &config)).as_deref(), Some("claude-fable-5-2"));
        let same = { let mut c = config; c.agent.backends.claude.review_model = String::new(); c };
        assert_eq!(model(claude_args(&review, &same)).as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn claude_stream_extracts_text_and_tool_names() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Dosyayı düzenliyorum"},{"type":"tool_use","name":"Edit","input":{"file_path":"a.ts"}},{"type":"tool_use","name":"Bash","input":{"command":"npx vitest run src"}}]}}"#;
        assert_eq!(claude_summary(line).unwrap(), "Dosyayı düzenliyorum · Araç: Edit a.ts · Araç: Bash `npx vitest run src`");
    }

    #[test]
    fn fatal_message_keeps_stderr_reason() {
        let m = fatal_message("error_during_execution", "Sonuç (error_during_execution):", "No conversation found with session ID: x");
        assert!(m.contains("No conversation found"), "{}", m);
        assert!(fatal_message("x", "gerçek hata", "").ends_with("gerçek hata"));
    }

    #[test]
    fn max_turns_is_not_fatal() {
        let line = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":"","num_turns":120,"total_cost_usd":4.2}"#;
        let result = parse_result_line(line).unwrap();
        assert!(!is_fatal_result(&result));
        assert_eq!(result.num_turns, 120);
        let other = parse_result_line(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"x"}"#).unwrap();
        assert!(is_fatal_result(&other));
    }

    #[test]
    fn last_tool_call_is_read_from_stream() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"a.py"}},{"type":"tool_use","name":"Bash","input":{"command":"bash /x/pytest.sh . tests/unit/a -q"}}]}}"#;
        let calls = tool_calls(line);
        assert_eq!(calls.last().unwrap(), &("Bash".to_string(), "bash /x/pytest.sh . tests/unit/a -q".to_string()));
        assert!(tool_calls(r#"{"type":"result"}"#).is_empty());
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        // Zombi de "ölü" sayılır.
        let out = std::process::Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    #[cfg(unix)]
    async fn children_of(root: i32, own_group: bool) -> Vec<ProcRow> {
        for _ in 0..40 {
            let rows = ps_rows().await.unwrap();
            let kids: Vec<ProcRow> = rows.into_iter().filter(|r| r.ppid == root).collect();
            // perl'in setpgrp'i bitene kadar beklenir.
            if kids.len() >= 2 && (!own_group || kids.iter().any(|k| k.pgid == k.pid)) { return kids; }
            sleep(Duration::from_millis(100)).await;
        }
        panic!("çocuk süreçler başlamadı");
    }

    /// Gerçek süreçlerle: Claude yerine geçen kabuk, biri kendi grubunda (Bash aracı gibi) iki çocuk açar. Kapanış ikisini
    /// de öldürür; testin kendi grubundaki ve ayrı gruptaki komşu süreçlere dokunmaz.
    #[cfg(unix)]
    #[tokio::test]
    async fn close_kills_claude_tree_and_spares_neighbours() {
        let mut same_group = Command::new("sleep").arg("300").kill_on_drop(true).spawn().unwrap();
        let mut own_group = Command::new("sleep").arg("300").process_group(0).kill_on_drop(true).spawn().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "perl -e 'setpgrp(0,0); exec \"sleep\", \"301\"' & sleep 302 & wait"]).process_group(0).kill_on_drop(true)
            .stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        let root = child.id().unwrap() as i32;
        let mut tree = ProcessTree::new(root);
        tree.snapshot().await.unwrap();
        assert!(tree.seen.iter().any(|(pid, pgid, _)| *pid == root && *pgid == root), "kök kendi grubunun lideri olarak kaydedilir");
        let kids = children_of(root, true).await;
        assert!(kids.iter().any(|k| k.pgid == k.pid), "bir çocuk kendi grubunda: {:?}", kids);
        tree.snapshot().await.unwrap();
        let t = std::time::Instant::now();
        let extra = tree.close(&mut child).await;
        assert!(extra >= 1, "kökün grubu dışındaki grup da kapatılır");
        assert!(t.elapsed() < TERM_GRACE, "TERM yetmeli, KILL beklenmemeli: {:?} {:?}", tree.plan(&ps_rows().await.unwrap()), kids);
        let _ = child.wait().await;
        sleep(Duration::from_millis(300)).await;
        for kid in &kids { assert!(!alive(kid.pid), "{:?} yaşıyor", kid); }
        assert!(same_group.try_wait().unwrap().is_none(), "testin grubundaki komşu öldürülmemeli");
        assert!(own_group.try_wait().unwrap().is_none(), "ayrı gruptaki komşu öldürülmemeli");
        let _ = same_group.kill().await;
        let _ = own_group.kill().await;
    }

    /// Kök kendi grubunun lideri değilse (grup kimliği alınamadı) yalnız kök öldürülür; gruba sinyal gitmez.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_group_identity_only_the_child_is_killed() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 303 & sleep 304 & wait"]).kill_on_drop(true).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        let root = child.id().unwrap() as i32;
        let mut tree = ProcessTree::new(root);
        tree.snapshot().await.unwrap();
        assert!(tree.seen.is_empty(), "testin grubundaki kök kaydedilmez");
        let kids = children_of(root, false).await;
        assert_eq!(tree.close(&mut child).await, 0);
        let _ = child.wait().await;
        sleep(Duration::from_millis(300)).await;
        assert!(kids.iter().all(|k| alive(k.pid)), "torunlara sinyal gitmemeli");
        for kid in &kids { unsafe { libc::kill(kid.pid, libc::SIGKILL); } }
    }

    #[test]
    fn result_line_carries_structured_output() {
        let line = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","num_turns":3,"total_cost_usd":0.5,"structured_output":{"status":"done"}}"#;
        let outcome = parse_result_line(line).unwrap();
        assert_eq!(outcome.structured.unwrap()["status"], "done");
        assert_eq!(outcome.num_turns, 3);
        assert!(parse_result_line(r#"{"type":"assistant"}"#).is_none());
    }
}
