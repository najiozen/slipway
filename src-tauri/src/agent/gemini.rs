//! Gemini CLI arka ucu: `gemini -p ... --output-format stream-json`.
//!
//! Belgelere ve kaynağa dayanan sözleşme (google-gemini/gemini-cli, docs/cli/headless.md, cli-reference,
//! packages/core/src/output/types.ts, packages/cli/src/gemini.tsx):
//! - `-p/--prompt` başsız kipi açar ve stdin'e eklenir (girdi = stdin + "\n\n" + istem). Uzun istem stdin'den gider.
//! - `-m/--model`, `--approval-mode default|auto_edit|yolo|plan`, `-o/--output-format text|json|stream-json`,
//!   `-r/--resume <latest|sıra|oturum kimliği>`, `--skip-trust` (bu oturum için klasöre güven).
//! - stream-json olayları: init{session_id, model}, message{role, content, delta?}, tool_use{tool_name, tool_id,
//!   parameters}, tool_result{tool_id, status, output?, error?}, error{severity, message},
//!   result{status, error?{type, message}, stats{total_tokens, input_tokens, output_tokens, cached, input, duration_ms,
//!   tool_calls, models}}. Ölümcül API hatası (ör. kota) `result` olayında status "error" ile gelir.
//! - `plan` onay kipi salt okunur diye belgelenir ama başsız kipte plan bitince YOLO'ya geçer ve güvenilmeyen klasörde
//!   default'a düşer; bu yüzden Slipway için güvenilir salt okunur kip sayılmaz.
use super::cli::{self, CliSpec, StreamParser};
use super::{AgentCapabilities, AgentOutcome, AgentRun, BackendFuture, BackendId, ErrorKind, RunContext, SessionMode, ToolProfile};
use crate::model::Config;
use serde_json::Value;

pub const GEMINI: BackendId = BackendId::new("gemini");
pub const SESSION_PREFIX: &str = "gemini:";
/// Akışı ve onay kipini Slipway yönetir; ayardaki ek argümanlar bunları ezemez.
const RESERVED: &[&str] = &["-p", "--prompt", "-o", "--output-format", "--approval-mode", "-y", "--yolo", "-r", "--resume", "-i", "--prompt-interactive",
    "-s", "--sandbox"];
/// Gizli olmayan Gemini ortamı. API anahtarı ortamdan geçmez; belgelenen `~/.gemini/.env` ya da önbellekli giriş kullanılır.
const ENV: &[&str] = &["GEMINI_CLI_HOME", "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_PROJECT_ID", "GOOGLE_CLOUD_LOCATION", "GOOGLE_APPLICATION_CREDENTIALS",
    "GEMINI_SANDBOX", "XDG_CONFIG_HOME"];

pub fn gemini_args(run: &AgentRun, config: &Config) -> Vec<String> {
    let settings = &config.agent.backends.gemini;
    let mut args = vec!["-p".into(), "Yukarıdaki görevi uygula; son yanıtı görevde istenen biçimde ver.".into(),
        "--output-format".into(), "stream-json".into(), "--approval-mode".into(), "yolo".into(), "--skip-trust".into()];
    // Kum havuzu ayardan (`agent.backends.gemini.sandbox`, varsayılan açık); ek argümanlarla açılıp kapanmaz.
    if settings.sandbox { args.push("--sandbox".into()); }
    if !settings.model.trim().is_empty() { args.extend(["--model".into(), settings.model.trim().into()]); }
    if let SessionMode::Resume(id) = &run.session {
        if let Some(id) = id.strip_prefix(SESSION_PREFIX) { args.extend(["--resume".into(), id.into()]); }
    }
    args.extend(cli::extra_args(&settings.extra_args, RESERVED));
    args
}

#[derive(Default)]
pub struct GeminiStream {
    outcome: AgentOutcome,
    completed: bool,
    /// `result` olayı geldi (başarılı ya da hatalı).
    ended: bool,
    error: Option<String>,
    /// Son araç çağrısından sonraki asistan metni: son mesaj.
    current: String,
    running: Vec<(String, String)>,
}

impl StreamParser for GeminiStream {
    fn event(&mut self, line: &str) -> Option<String> {
        let value: Value = serde_json::from_str(line).ok()?;
        match value["type"].as_str()? {
            "init" => {
                self.outcome.session_id = value["session_id"].as_str().filter(|s| !s.is_empty()).map(String::from);
                Some(format!("Gemini modeli: {}", value["model"].as_str().unwrap_or("?")))
            }
            "message" if value["role"] == "assistant" => {
                let content = value["content"].as_str().unwrap_or_default();
                if value["delta"].as_bool() == Some(true) { self.current.push_str(content); } else { self.current = content.into(); }
                None
            }
            "tool_use" => {
                let note: String = std::mem::take(&mut self.current).trim().chars().take(600).collect();
                let name = value["tool_name"].as_str().unwrap_or("?");
                let tool = if let Some(command) = value["parameters"]["command"].as_str() {
                    self.running.push((value["tool_id"].as_str().unwrap_or(command).into(), command.into()));
                    format!("Araç: shell `{}`", command.chars().take(200).collect::<String>())
                } else {
                    let path = value["parameters"]["file_path"].as_str().or_else(|| value["parameters"]["path"].as_str()).unwrap_or_default();
                    format!("Araç: {} {}", name, path).trim_end().to_string()
                };
                Some(if note.is_empty() { tool } else { format!("{}\n{}", note, tool) })
            }
            "tool_result" => {
                let id = value["tool_id"].as_str().unwrap_or_default();
                self.running.retain(|(running, _)| running != id);
                let detail = value["output"].as_str().or_else(|| value["error"]["message"].as_str()).unwrap_or_default();
                Some(format!("Araç sonucu: {} · {}", value["status"].as_str().unwrap_or("?"), detail.chars().take(400).collect::<String>()))
            }
            "error" => Some(format!("Gemini {}: {}", value["severity"].as_str().unwrap_or("uyarı"), value["message"].as_str().unwrap_or_default().chars().take(600).collect::<String>())),
            "result" => {
                let stats = &value["stats"];
                self.outcome.input_tokens += stats["input_tokens"].as_u64().unwrap_or(0);
                self.outcome.cached_input_tokens += stats["cached"].as_u64().unwrap_or(0);
                self.outcome.output_tokens += stats["output_tokens"].as_u64().unwrap_or(0);
                self.outcome.num_turns += 1;
                self.ended = true;
                if value["status"] == "success" {
                    self.completed = true;
                    self.outcome.subtype = "success".into();
                    Some(format!("Gemini token: giriş {} (önbellek {}), çıkış {}; USD maliyeti bildirilmedi.", self.outcome.input_tokens, self.outcome.cached_input_tokens, self.outcome.output_tokens))
                } else {
                    let message = value["error"]["message"].as_str().unwrap_or("Bilinmeyen Gemini hatası");
                    let kind = value["error"]["type"].as_str().map(|t| format!("{}: ", t)).unwrap_or_default();
                    self.error = Some(format!("{}{}", kind, message));
                    Some(format!("Gemini hata: {}{}", kind, message.chars().take(600).collect::<String>()))
                }
            }
            _ => None,
        }
    }
    fn session_id(&self) -> Option<&str> { self.outcome.session_id.as_deref() }
    fn completed(&self) -> bool { self.completed && self.error.is_none() }
    fn finished(&self) -> bool { self.ended }
    fn error(&self) -> Option<&str> { self.error.as_deref() }
    fn running_command(&self) -> Option<&str> { self.running.last().map(|(_, c)| c.as_str()) }
    fn outcome(mut self) -> AgentOutcome {
        self.outcome.text = std::mem::take(&mut self.current);
        self.outcome.is_error = self.error.is_some();
        self.outcome
    }
}

pub struct GeminiBackend;
impl super::AgentBackend for GeminiBackend {
    fn id(&self) -> BackendId { GEMINI }
    fn name(&self) -> &'static str { "Gemini CLI" }
    fn session_prefix(&self) -> &'static str { SESSION_PREFIX }
    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities { read_only_mode: false, schema_enforced: false, resume: true, reports_cost: false }
    }
    fn classify_error(&self, error: &str) -> ErrorKind { if cli::provider_limit(error) { ErrorKind::UsageLimit } else { ErrorKind::Other } }
    fn run<'a>(&'a self, context: RunContext<'a>) -> BackendFuture<'a, Result<AgentOutcome, String>> {
        Box::pin(async move {
            let RunContext { config, worktree, run, cancel, log, on_session } = context;
            if run.tools == ToolProfile::ReadOnly { return Err("Gemini CLI güvenilir salt okunur kip sunmuyor; bu tur başka bir ajanla koşmalı.".into()); }
            let settings = &config.agent.backends.gemini;
            let spec = CliSpec {
                name: "Gemini CLI",
                program: cli::executable(&settings.path, "gemini", config),
                args: gemini_args(run, config),
                stdin: cli::prompt(run, "GEMINI"),
                session_prefix: SESSION_PREFIX,
                env_extra: ENV,
                env: Vec::new(),
                is_limit: cli::provider_limit,
                timeout: cli::effective_timeout(run, settings.timeout_minutes),
            };
            cli::run_jsonl::<GeminiStream>(spec, config, worktree, run, cancel, log, on_session).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentBackend;
    use tokio::time::Duration;

    fn run() -> AgentRun {
        AgentRun { label: "coding".into(), issue_id: "ABC-1".into(), prompt: "task".into(), session: SessionMode::New("local".into()), max_turns: 20,
            timeout: Duration::from_secs(5), tools: ToolProfile::Coding, schema: Some(crate::prompts::REPORT_SCHEMA) }
    }
    fn option(args: &[String], key: &str) -> Option<String> { args.windows(2).find(|w| w[0] == key).map(|w| w[1].clone()) }
    fn parse(fixture: &str) -> (GeminiStream, Vec<String>) {
        let mut stream = GeminiStream::default();
        let logs = fixture.lines().filter_map(|l| stream.event(l)).collect();
        (stream, logs)
    }

    #[test]
    fn args_use_documented_headless_flags_and_resume_only_own_sessions() {
        let config = { let mut c = Config::default(); c.agent.backends.gemini.model = "gemini-2.5-pro".into();
            c.agent.backends.gemini.extra_args = vec!["--yolo".into(), "--output-format=json".into(), "--include-directories".into(), "/x".into()]; c };
        let args = gemini_args(&run(), &config);
        assert_eq!(option(&args, "--output-format").as_deref(), Some("stream-json"));
        assert_eq!(option(&args, "--approval-mode").as_deref(), Some("yolo"));
        assert_eq!(option(&args, "--model").as_deref(), Some("gemini-2.5-pro"));
        assert!(args.contains(&"--skip-trust".to_string()) && args.contains(&"--include-directories".to_string()));
        assert!(args.contains(&"--sandbox".to_string()), "kum havuzu varsayılan açık");
        assert!(!args.iter().any(|a| a == "--yolo" || a == "--output-format=json" || a == "--resume"));
        assert_eq!(args.iter().filter(|a| *a == "-p").count(), 1);
        let resumed = gemini_args(&AgentRun { session: SessionMode::Resume("gemini:abc".into()), ..run() }, &config);
        assert_eq!(option(&resumed, "--resume").as_deref(), Some("abc"));
        let foreign = gemini_args(&AgentRun { session: SessionMode::Resume("codex:abc".into()), ..run() }, &Config::default());
        assert!(!foreign.iter().any(|a| a == "--resume" || a == "--model"));
    }

    #[test]
    fn success_fixture_yields_session_last_message_report_and_tokens() {
        let (stream, logs) = parse(include_str!("../../tests/fixtures/gemini-success.jsonl"));
        assert!(stream.completed() && stream.error().is_none());
        assert_eq!(stream.session_id(), Some("9f1c2a7e-4b4d-4c55-9a51-0d2f3f6b8e10"));
        assert!(logs.iter().any(|l| l.contains("Araç: shell `bash /checks/pytest.sh")));
        assert!(logs.iter().any(|l| l.starts_with("Gemini token:")));
        let outcome = stream.outcome();
        assert_eq!((outcome.input_tokens, outcome.cached_input_tokens, outcome.output_tokens, outcome.num_turns), (18234, 4096, 512, 1));
        assert!(!outcome.text.contains("Testleri koşuyorum"), "araçtan önceki metin son mesaj değil");
        let structured = cli::structured_from_text(&outcome.text);
        let report = crate::rules::extract_report(structured.as_ref(), &outcome.text).unwrap();
        assert_eq!(report.status, "done");
        assert_eq!(report.files, ["src/lib.rs"]);
    }

    #[test]
    fn quota_fixture_is_an_error_classified_as_usage_limit() {
        let (stream, _) = parse(include_str!("../../tests/fixtures/gemini-quota.jsonl"));
        assert!(!stream.completed() && stream.finished());
        let error = stream.error().unwrap().to_string();
        assert!(error.contains("RESOURCE_EXHAUSTED") || error.contains("Quota"), "{}", error);
        assert_eq!(GeminiBackend.classify_error(&error), ErrorKind::UsageLimit);
        assert_eq!(GeminiBackend.classify_error("connection reset"), ErrorKind::Other);
    }

    #[test]
    fn capabilities_mark_missing_read_only_and_schema() {
        let caps = GeminiBackend.capabilities();
        assert!(!caps.read_only_mode && !caps.schema_enforced && caps.resume);
        assert!(GeminiStream::default().event("bozuk").is_none());
        assert!(GeminiStream::default().event(r#"{"type":"gelecek"}"#).is_none());
    }

    #[cfg(unix)]
    fn fake_cli(dir: &std::path::Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-gemini");
        std::fs::write(&path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    fn temp() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("slipway-gemini-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_to_end_success_reads_stdin_prompt_and_reports_session() {
        let dir = temp();
        let fixture = dir.join("ok.jsonl");
        std::fs::write(&fixture, include_str!("../../tests/fixtures/gemini-success.jsonl")).unwrap();
        let seen = dir.join("stdin.txt");
        let path = fake_cli(&dir, &format!("if env | /usr/bin/grep -E '^(CLAUDE|GEMINI_API_KEY)' >/dev/null; then exit 9; fi\ncat > '{}'\ncat '{}'", seen.display(), fixture.display()));
        let config = { let mut c = Config::default(); c.agent.backend = "gemini".into(); c.agent.fallback = vec![]; c.agent.backends.gemini.path = path; c };
        let mut run = run();
        let mut sessions = Vec::new();
        let outcome = crate::agent::run_agent(&config, &dir, &mut run, &std::sync::atomic::AtomicBool::new(false), |_| {}, |id| sessions.push(id.to_string()), &std::sync::Mutex::new(None)).await.unwrap();
        assert_eq!(outcome.structured.unwrap()["status"], "done");
        assert_eq!(sessions, ["gemini:9f1c2a7e-4b4d-4c55-9a51-0d2f3f6b8e10"]);
        assert!(std::fs::read_to_string(&seen).unwrap().starts_with("task"), "istem stdin'den gider");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_to_end_quota_falls_back_to_next_backend() {
        let dir = temp();
        let fixture = dir.join("quota.jsonl");
        std::fs::write(&fixture, include_str!("../../tests/fixtures/gemini-quota.jsonl")).unwrap();
        let gemini = fake_cli(&dir, &format!("cat >/dev/null\ncat '{}'\nexit 1", fixture.display()));
        let codex_path = dir.join("fake-codex");
        std::fs::write(&codex_path, "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"fb\"}' '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"{\\\"answer\\\":\\\"codex\\\"}\"}}' '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n").unwrap();
        { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&codex_path, std::fs::Permissions::from_mode(0o700)).unwrap(); }
        let config = { let mut c = Config::default(); c.agent.backend = "gemini".into(); c.agent.fallback = vec!["codex".into()];
            c.agent.backends.gemini.path = gemini; c.agent.backends.codex.path = codex_path.to_string_lossy().into_owned(); c };
        let mut run = AgentRun { schema: None, ..run() };
        let mut logs = Vec::new();
        let outcome = crate::agent::run_agent(&config, &dir, &mut run, &std::sync::atomic::AtomicBool::new(false), |l| logs.push(l), |_| {}, &std::sync::Mutex::new(None)).await.unwrap();
        assert_eq!(outcome.structured.unwrap()["answer"], "codex");
        assert!(logs.iter().any(|l| l.contains("Gemini CLI kullanım sınırı doldu") && l.ends_with("aşama Codex ile sürüyor.")), "{:?}", logs);
        assert!(matches!(run.session, SessionMode::Resume(ref id) if id == "codex:fb"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_cancel_kill_the_process_tree() {
        for cancel_run in [false, true] {
            let dir = temp();
            let pidfile = dir.join("child.pid");
            // Kök, arka planda bir torun açar; kapanışta ikisi de ölmeli.
            let path = fake_cli(&dir, &format!("cat >/dev/null\n/bin/sleep 60 &\necho $! > '{}'\nprintf '%s\\n' '{{\"type\":\"init\",\"session_id\":\"pending\",\"model\":\"m\"}}' '{{\"type\":\"tool_use\",\"tool_name\":\"run_shell_command\",\"tool_id\":\"t1\",\"parameters\":{{\"command\":\"bash /checks/pytest.sh . tests/unit\"}}}}'\nexec /bin/sleep 60", pidfile.display()));
            let config = { let mut c = Config::default(); c.agent.backends.gemini.path = path; c };
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let mut run = AgentRun { timeout: Duration::from_millis(700), ..run() };
            let error = GeminiBackend.run(RunContext { config: &config, worktree: &dir, run: &mut run, cancel: &cancel, log: &mut |_| {},
                on_session: &mut |_| { if cancel_run { cancel.store(true, std::sync::atomic::Ordering::SeqCst); } } }).await.unwrap_err();
            if cancel_run { assert!(error.contains("durduruldu"), "{}", error); } else { assert!(crate::rules::is_test_wait_timeout(&error), "{}", error); }
            assert!(matches!(run.session, SessionMode::Resume(ref id) if id == "gemini:pending"));
            let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
            let mut alive = true;
            for _ in 0..40 {
                let out = std::process::Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
                let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if stat.is_empty() || stat.starts_with('Z') { alive = false; break; }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(!alive, "torun süreç kapanmadı");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn read_only_run_is_refused_by_the_backend_itself() {
        let mut run = AgentRun { tools: ToolProfile::ReadOnly, ..run() };
        let error = GeminiBackend.run(RunContext { config: &Config::default(), worktree: std::path::Path::new("."), run: &mut run,
            cancel: &std::sync::atomic::AtomicBool::new(false), log: &mut |_| {}, on_session: &mut |_| {} }).await.unwrap_err();
        assert!(error.contains("salt okunur"));
    }
}
