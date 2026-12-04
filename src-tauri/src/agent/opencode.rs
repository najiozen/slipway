//! opencode arka ucu: `opencode run --format json`.
//!
//! Kaynağa dayanan sözleşme (anomalyco/opencode, eski adı sst/opencode; dev dalı packages/cli/src/commands/commands.ts,
//! run/run.ts, run/noninteractive.ts ve v1.19.6 packages/opencode/src/cli/cmd/run.ts; opencode.ai/docs/cli, models):
//! - `run [message..]`; konum argümanı yoksa ve stdin terminal değilse istem stdin'den okunur.
//! - `-m/--model provider/model`, `--agent <ad>`, `--format default|json`, `-s/--session <kimlik>`, `--auto`
//!   (açıkça reddedilmeyen izinleri onaylar; yoksa run izin isteklerini otomatik reddeder).
//! - JSON olayları `{type, timestamp, sessionID, ...}`: text{part{messageID, text}}, reasoning, step_start,
//!   step_finish{part{reason, cost, tokens}}, tool_use{part{tool, state{status, input, output|error}}},
//!   error{error{type?, message? | name, data.message}}. Ayrıca retry ve background_wait. Hata çıkış kodu 1.
//! - Sonuç olayı yoktur: başarı = en az bir step_finish, hata olayı yok ve çıkış kodu 0.
//! - Yerleşik `plan` ajanı dosya düzenlemesini reddeder ama V2 izinlerinde kabuk komutları açık kalır; Slipway için
//!   güvenilir salt okunur kip sayılmaz.
use super::cli::{self, CliSpec, StreamParser};
use super::{AgentCapabilities, AgentOutcome, AgentRun, BackendFuture, BackendId, ErrorKind, RunContext, SessionMode, ToolProfile};
use crate::model::Config;
use serde_json::Value;

pub const OPENCODE: BackendId = BackendId::new("opencode");
pub const SESSION_PREFIX: &str = "opencode:";
const RESERVED: &[&str] = &["--format", "-s", "--session", "-c", "--continue", "--auto", "--yolo", "--dangerously-skip-permissions", "--fork", "--attach", "--server", "-i", "--interactive"];
/// opencode yapılandırma ve oturum klasörleri XDG altındadır; sağlayıcı anahtarları ortamdan geçmez (`/connect` ile saklanır).
const ENV: &[&str] = &["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "OPENCODE_DB", "OPENCODE_DISABLE_FREE_MODELS"];

/// Ağ çıkışı yapan bilinen kabuk komutları; opencode izin yapılandırmasında reddedilir (Claude DENY_LIST ile aynı aile).
pub const NETWORK_COMMANDS: &[&str] = &["curl", "wget", "nc", "ncat", "ssh", "scp", "sftp", "rsync"];

/// `OPENCODE_CONFIG_CONTENT` ile verilen izin yapılandırması (opencode V1 belgesi: `permission.bash` glob → allow/ask/deny,
/// son eşleşen kural kazanır; `--auto` açıkça reddedilmeyen izinleri onaylar, `deny` her zaman uygulanır).
/// OPENCODE_CONFIG_CONTENT depo içi `opencode.json`'dan sonra okunur; depo bu kuralları gevşetemez. Bu bir işletim
/// sistemi kum havuzu değildir: glob eşleşmesi kabuk yorumlamasını kapsamaz (ör. değişkenle kurulmuş komut).
pub fn permission_config() -> String {
    let mut bash = serde_json::Map::new();
    bash.insert("*".into(), "allow".into());
    for command in NETWORK_COMMANDS {
        for pattern in [command.to_string(), format!("{command} *"), format!("* {command} *"), format!("*|{command} *"), format!("*;{command} *"), format!("*({command} *")] {
            bash.insert(pattern, "deny".into());
        }
    }
    serde_json::json!({ "permission": { "bash": Value::Object(bash), "external_directory": "deny" } }).to_string()
}

pub fn opencode_args(run: &AgentRun, config: &Config) -> Vec<String> {
    let settings = &config.agent.backends.opencode;
    let mut args = vec!["run".into(), "--format".into(), "json".into(), "--auto".into()];
    if !settings.model.trim().is_empty() { args.extend(["--model".into(), settings.model.trim().into()]); }
    if !settings.agent.trim().is_empty() { args.extend(["--agent".into(), settings.agent.trim().into()]); }
    if let SessionMode::Resume(id) = &run.session {
        if let Some(id) = id.strip_prefix(SESSION_PREFIX) { args.extend(["--session".into(), id.into()]); }
    }
    args.extend(cli::extra_args(&settings.extra_args, RESERVED));
    args
}

#[derive(Default)]
pub struct OpencodeStream {
    outcome: AgentOutcome,
    steps: u64,
    error: Option<String>,
    message: String,
    text: String,
}

fn error_message(error: &Value) -> String {
    error["message"].as_str().or_else(|| error["data"]["message"].as_str()).map(String::from)
        .or_else(|| error["name"].as_str().map(String::from))
        .unwrap_or_else(|| if error.is_null() { "Bilinmeyen opencode hatası".into() } else { error.to_string() })
}

impl StreamParser for OpencodeStream {
    fn event(&mut self, line: &str) -> Option<String> {
        let value: Value = serde_json::from_str(line).ok()?;
        if let Some(id) = value["sessionID"].as_str().filter(|s| !s.is_empty()) {
            if self.outcome.session_id.is_none() { self.outcome.session_id = Some(id.into()); }
        }
        let part = &value["part"];
        match value["type"].as_str()? {
            "text" => {
                // Son mesaj: aynı messageID'nin metin parçaları; yeni mesaj gelince önceki bırakılır.
                let message = part["messageID"].as_str().unwrap_or_default();
                if message != self.message { self.message = message.into(); self.text.clear(); }
                self.text.push_str(part["text"].as_str().unwrap_or_default());
                None
            }
            "step_finish" => {
                self.steps += 1;
                self.outcome.num_turns += 1;
                let tokens = &part["tokens"];
                self.outcome.input_tokens += tokens["input"].as_u64().unwrap_or(0);
                self.outcome.cached_input_tokens += tokens["cache"]["read"].as_u64().unwrap_or(0);
                self.outcome.output_tokens += tokens["output"].as_u64().unwrap_or(0) + tokens["reasoning"].as_u64().unwrap_or(0);
                self.outcome.cost_usd += part["cost"].as_f64().unwrap_or(0.0);
                (part["reason"] != "tool-calls").then(|| format!("opencode token: giriş {} (önbellek {}), çıkış {}; maliyet {:.4} USD.",
                    self.outcome.input_tokens, self.outcome.cached_input_tokens, self.outcome.output_tokens, self.outcome.cost_usd))
            }
            "tool_use" => {
                let state = &part["state"];
                let tool = part["tool"].as_str().unwrap_or("?");
                let input = state["input"]["command"].as_str().or_else(|| state["input"]["filePath"].as_str()).unwrap_or_default();
                let result = state["output"].as_str().map(String::from).or_else(|| state["error"].as_str().map(String::from)).unwrap_or_default();
                Some(format!("Araç: {} `{}` {} · {}", tool, input.chars().take(200).collect::<String>(), state["status"].as_str().unwrap_or("?"),
                    result.chars().take(400).collect::<String>()))
            }
            "retry" => Some(format!("opencode yeniden deniyor ({}): {}", value["attempt"], error_message(&value["error"]).chars().take(300).collect::<String>())),
            "error" => {
                let message = error_message(&value["error"]);
                let kind = value["error"]["type"].as_str().filter(|t| *t != "unknown").map(|t| format!("{}: ", t)).unwrap_or_default();
                self.error = Some(format!("{}{}", kind, message));
                Some(format!("opencode hata: {}{}", kind, message.chars().take(600).collect::<String>()))
            }
            _ => None,
        }
    }
    fn session_id(&self) -> Option<&str> { self.outcome.session_id.as_deref() }
    fn completed(&self) -> bool { self.steps > 0 && self.error.is_none() }
    /// Ara adımlar da step_finish yazar; son olay olmadığı için bitiş süreç çıkışından anlaşılır.
    fn finished(&self) -> bool { false }
    fn error(&self) -> Option<&str> { self.error.as_deref() }
    fn outcome(mut self) -> AgentOutcome {
        self.outcome.text = std::mem::take(&mut self.text);
        self.outcome.subtype = if self.error.is_some() { "error".into() } else { "success".into() };
        self.outcome.is_error = self.error.is_some();
        self.outcome
    }
}

pub struct OpencodeBackend;
impl super::AgentBackend for OpencodeBackend {
    fn id(&self) -> BackendId { OPENCODE }
    fn name(&self) -> &'static str { "opencode" }
    fn session_prefix(&self) -> &'static str { SESSION_PREFIX }
    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities { read_only_mode: false, schema_enforced: false, resume: true, reports_cost: true }
    }
    fn classify_error(&self, error: &str) -> ErrorKind { if cli::provider_limit(error) { ErrorKind::UsageLimit } else { ErrorKind::Other } }
    fn run<'a>(&'a self, context: RunContext<'a>) -> BackendFuture<'a, Result<AgentOutcome, String>> {
        Box::pin(async move {
            let RunContext { config, worktree, run, cancel, log, on_session } = context;
            if run.tools == ToolProfile::ReadOnly { return Err("opencode güvenilir salt okunur kip sunmuyor; bu tur başka bir ajanla koşmalı.".into()); }
            let settings = &config.agent.backends.opencode;
            let spec = CliSpec {
                name: "opencode",
                program: cli::executable(&settings.path, "opencode", config),
                args: opencode_args(run, config),
                stdin: cli::prompt(run, "OPENCODE"),
                session_prefix: SESSION_PREFIX,
                env_extra: ENV,
                env: vec![("OPENCODE_CONFIG_CONTENT".into(), permission_config())],
                is_limit: cli::provider_limit,
                timeout: cli::effective_timeout(run, settings.timeout_minutes),
            };
            cli::run_jsonl::<OpencodeStream>(spec, config, worktree, run, cancel, log, on_session).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentBackend;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::time::Duration;

    fn run() -> AgentRun {
        AgentRun { label: "coding".into(), issue_id: "ABC-1".into(), prompt: "task".into(), session: SessionMode::New("local".into()), max_turns: 20,
            timeout: Duration::from_secs(5), tools: ToolProfile::Coding, schema: Some(crate::prompts::REPORT_SCHEMA) }
    }
    fn option(args: &[String], key: &str) -> Option<String> { args.windows(2).find(|w| w[0] == key).map(|w| w[1].clone()) }
    fn parse(fixture: &str) -> (OpencodeStream, Vec<String>) {
        let mut stream = OpencodeStream::default();
        let logs = fixture.lines().filter_map(|l| stream.event(l)).collect();
        (stream, logs)
    }

    #[test]
    fn args_use_run_json_auto_and_resume_only_own_sessions() {
        let config = { let mut c = Config::default(); c.agent.backends.opencode.model = "anthropic/claude-sonnet-5-5".into(); c.agent.backends.opencode.agent = "build".into();
            c.agent.backends.opencode.extra_args = vec!["--format=default".into(), "--thinking".into(), "-c".into()]; c };
        let args = opencode_args(&run(), &config);
        assert_eq!(args[0], "run");
        assert_eq!(option(&args, "--format").as_deref(), Some("json"));
        assert_eq!(option(&args, "--model").as_deref(), Some("anthropic/claude-sonnet-5-5"));
        assert_eq!(option(&args, "--agent").as_deref(), Some("build"));
        assert!(args.contains(&"--auto".to_string()) && args.contains(&"--thinking".to_string()));
        assert!(!args.iter().any(|a| a == "--format=default" || a == "-c" || a == "--session" || a == "task"), "istem argümanda değil, stdin'de");
        let resumed = opencode_args(&AgentRun { session: SessionMode::Resume("opencode:ses_1".into()), ..run() }, &config);
        assert_eq!(option(&resumed, "--session").as_deref(), Some("ses_1"));
        assert!(!opencode_args(&AgentRun { session: SessionMode::Resume("gemini:x".into()), ..run() }, &Config::default()).iter().any(|a| a == "--session" || a == "--model" || a == "--agent"));
    }

    #[test]
    fn permission_config_denies_network_commands_after_wildcard_allow() {
        let value: Value = serde_json::from_str(&permission_config()).unwrap();
        let bash = value["permission"]["bash"].as_object().unwrap();
        let keys: Vec<&String> = bash.keys().collect();
        assert_eq!(keys[0], "*", "son eşleşen kazanır: genel izin önce");
        assert_eq!(bash["*"], "allow");
        for command in ["curl", "wget", "nc", "ssh", "scp"] {
            for pattern in [command.to_string(), format!("{command} *"), format!("* {command} *")] {
                assert_eq!(bash[&pattern], "deny", "{pattern}");
            }
        }
        assert_eq!(value["permission"]["external_directory"], "deny");
    }

    #[test]
    fn success_fixture_yields_last_message_report_tokens_and_cost() {
        let (stream, logs) = parse(include_str!("../../tests/fixtures/opencode-success.jsonl"));
        assert!(stream.completed() && !stream.finished());
        assert_eq!(stream.session_id(), Some("ses_7a1b2c3d4e5fSlipwayTest1"));
        assert!(logs.iter().any(|l| l.starts_with("Araç: bash `bash /checks/pytest.sh . tests/unit` completed")));
        assert_eq!(logs.iter().filter(|l| l.starts_with("opencode token:")).count(), 1, "ara adım token satırı yazmaz");
        let outcome = stream.outcome();
        assert_eq!((outcome.input_tokens, outcome.cached_input_tokens, outcome.output_tokens, outcome.num_turns), (21000, 8000, 700, 2));
        assert!((outcome.cost_usd - 0.0421).abs() < 1e-9);
        assert!(!outcome.text.contains("Önce testleri"), "önceki mesaj son mesaj değil");
        let report = crate::rules::extract_report(cli::structured_from_text(&outcome.text).as_ref(), &outcome.text).unwrap();
        assert_eq!(report.status, "done");
        assert_eq!(report.files, ["src/lib.rs"]);
    }

    #[test]
    fn rate_limit_fixture_is_usage_limit_and_old_error_shape_is_read() {
        let (stream, _) = parse(include_str!("../../tests/fixtures/opencode-ratelimit.jsonl"));
        assert!(!stream.completed());
        let error = stream.error().unwrap().to_string();
        assert_eq!(OpencodeBackend.classify_error(&error), ErrorKind::UsageLimit, "{}", error);
        let mut old = OpencodeStream::default();
        old.event(r#"{"type":"error","timestamp":1,"sessionID":"ses_x","error":{"name":"APIError","data":{"message":"Overloaded","statusCode":529}}}"#);
        assert_eq!(old.error(), Some("Overloaded"));
        assert_eq!(OpencodeBackend.classify_error("Overloaded"), ErrorKind::Other);
        let caps = OpencodeBackend.capabilities();
        assert!(!caps.read_only_mode && !caps.schema_enforced && caps.resume && caps.reports_cost);
    }

    #[cfg(unix)]
    fn setup(body: &str) -> (std::path::PathBuf, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("slipway-opencode-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fake-opencode");
        std::fs::write(&path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir.clone(), path.to_string_lossy().into_owned())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_to_end_success_and_nonzero_exit_failure() {
        let (dir, _) = setup("");
        let fixture = dir.join("ok.jsonl");
        std::fs::write(&fixture, include_str!("../../tests/fixtures/opencode-success.jsonl")).unwrap();
        for (exit, ok) in [(0, true), (2, false)] {
            let script = dir.join(format!("fake-{}", exit));
            std::fs::write(&script, format!("#!/bin/sh\nif [ \"$1\" != run ]; then exit 7; fi\ncat >/dev/null\ncat '{}'\nexit {}\n", fixture.display(), exit)).unwrap();
            { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap(); }
            let config = { let mut c = Config::default(); c.agent.backend = "opencode".into(); c.agent.fallback = vec![]; c.agent.backends.opencode.path = script.to_string_lossy().into_owned(); c };
            let mut run = run();
            let result = crate::agent::run_agent(&config, &dir, &mut run, &AtomicBool::new(false), |_| {}, |_| {}, &std::sync::Mutex::new(None)).await;
            if ok {
                let outcome = result.unwrap();
                assert_eq!(outcome.structured.unwrap()["status"], "done");
                assert!(outcome.cost_usd > 0.0);
            } else { assert!(result.unwrap_err().contains("çıkış kodu 2")); }
            assert!(matches!(run.session, SessionMode::Resume(ref id) if id == "opencode:ses_7a1b2c3d4e5fSlipwayTest1"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_to_end_rate_limit_falls_back_to_gemini_then_succeeds() {
        let (dir, opencode) = setup("");
        let limit = dir.join("limit.jsonl");
        std::fs::write(&limit, include_str!("../../tests/fixtures/opencode-ratelimit.jsonl")).unwrap();
        std::fs::write(&opencode, format!("#!/bin/sh\ncat >/dev/null\ncat '{}'\nexit 1\n", limit.display())).unwrap();
        let ok = dir.join("ok.jsonl");
        std::fs::write(&ok, include_str!("../../tests/fixtures/gemini-success.jsonl")).unwrap();
        let gemini = dir.join("fake-gemini");
        std::fs::write(&gemini, format!("#!/bin/sh\ncat >/dev/null\ncat '{}'\n", ok.display())).unwrap();
        { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&gemini, std::fs::Permissions::from_mode(0o700)).unwrap(); }
        let config = { let mut c = Config::default(); c.agent.backend = "opencode".into(); c.agent.fallback = vec!["gemini".into()];
            c.agent.backends.opencode.path = opencode; c.agent.backends.gemini.path = gemini.to_string_lossy().into_owned(); c };
        let mut run = run();
        let mut logs = Vec::new();
        let outcome = crate::agent::run_agent(&config, &dir, &mut run, &AtomicBool::new(false), |l| logs.push(l), |_| {}, &std::sync::Mutex::new(None)).await.unwrap();
        assert_eq!(outcome.structured.unwrap()["status"], "done");
        assert!(logs.iter().any(|l| l.starts_with("opencode kullanım sınırı doldu") && l.ends_with("aşama Gemini CLI ile sürüyor.")), "{:?}", logs);
        assert!(run.prompt.contains("Backend değişti"), "oturum ajan değişince yeniden başlar");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_cancel_kill_the_process_tree() {
        for cancel_run in [false, true] {
            let (dir, path) = setup("");
            let pidfile = dir.join("child.pid");
            std::fs::write(&path, format!("#!/bin/sh\ncat >/dev/null\n/bin/sleep 60 &\necho $! > '{}'\nprintf '%s\\n' '{{\"type\":\"step_start\",\"timestamp\":1,\"sessionID\":\"ses_wait\",\"part\":{{\"type\":\"step-start\"}}}}'\nexec /bin/sleep 60\n", pidfile.display())).unwrap();
            let config = { let mut c = Config::default(); c.agent.backends.opencode.path = path; c };
            let cancel = AtomicBool::new(false);
            let mut run = AgentRun { timeout: Duration::from_millis(700), ..run() };
            let error = OpencodeBackend.run(RunContext { config: &config, worktree: &dir, run: &mut run, cancel: &cancel, log: &mut |_| {},
                on_session: &mut |_| { if cancel_run { cancel.store(true, Ordering::SeqCst); } } }).await.unwrap_err();
            assert!(error.contains(if cancel_run { "durduruldu" } else { "dakika içinde bitmedi" }), "{}", error);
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
}
