//! CLI süreçleri için ortak ortam, süreç ağacı ve test yığını temizliği.
use crate::model::Config;
use crate::rules::{claude_stack_project, detect_node_bin, kill_plan, parse_ps_rows, proc_id, tree_ids, KillPlan, ProcId, ProcRow};
#[cfg(unix)]
use crate::rules::signal_target_ok;
use std::{collections::HashSet, path::{Path, PathBuf}, process::Stdio};
use tokio::{process::Command, time::{sleep, timeout, Duration}};

/// Ajanlar ve kontrol betiği için ortak ortam: Node 20 PATH başında, CI işareti, etkileşim kapalı.
/// Görsel doğrulama kimlik dosyası: ayar boşsa kontrol betiğinin yanındaki `../visual.env`.
pub fn visual_env_path(config: &Config) -> Option<PathBuf> {
    if !config.workspace.visual_env_file.trim().is_empty() { return Some(PathBuf::from(config.workspace.visual_env_file.trim())); }
    if config.workspace.check_script.trim().is_empty() { return None; }
    Path::new(config.workspace.check_script.trim()).parent().and_then(|d| d.parent()).map(|d| d.join("visual.env"))
}

pub fn job_env(config: &Config, issue_id: &str) -> Vec<(String, String)> {
    // Node başta, sonra Slipway'in PATH'i, sonra yoksa platformun ek klasörleri (ayırıcı Windows'ta `;`).
    let node = detect_node_bin(&config.workspace.node_bin_dir);
    let path = crate::platform::compose_path(&std::env::var("PATH").unwrap_or_default(), node.as_deref(), &crate::platform::extra_bin_dirs());
    let mut env = vec![
        ("PATH".into(), path),
        ("CI".into(), "1".into()),
        ("NO_COLOR".into(), "1".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("NPM_CONFIG_UPDATE_NOTIFIER".into(), "false".into()),
        ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
    ];
    let home = crate::platform::home_string();
    if let Some(dir) = crate::rules::claude_config_dir(&config.agent.backends.claude.config_dir, &home) {
        env.push(("CLAUDE_CONFIG_DIR".into(), dir));
    }
    if !config.workspace.workspace_root.is_empty() && !issue_id.is_empty() {
        // Görsel çıktı `<kök>/.<önek>-checks/visual/<iş>`; visual.sh yolu `SLIPWAY_VISUAL_OUT`'tan okur.
        let out = config.checks_work_dir().join("visual").join(issue_id);
        env.extend(crate::rules::branded_env("VISUAL_OUT", &out.to_string_lossy()));
    }
    if let Some(path) = visual_env_path(config) {
        env.extend(crate::rules::branded_env("VISUAL_ENV", &path.to_string_lossy()));
    }
    env
}

/// Görsel doğrulama kimliği (`A11Y_USER`/`A11Y_PASSWORD`) yalnız Slipway'in kendi koştuğu betiklere (`set_script_env`)
/// verilir; ajan ortamına girmez. Ajanın çağırdığı visual.sh kimliği `SLIPWAY_VISUAL_ENV` dosyasından kendisi okur
/// (ör. `A11Y_USER` boşsa bu dosyayı `source` eder).
pub fn visual_credentials(config: &Config) -> Vec<(String, String)> {
    let mut env = Vec::new();
    let Some(path) = visual_env_path(config) else { return env };
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim().trim_start_matches("export ").trim();
                if matches!(key, "A11Y_USER" | "A11Y_PASSWORD") {
                    env.push((key.into(), value.trim().trim_matches('"').trim_matches('\'').into()));
                }
            }
        }
    }
    env
}

/// Gizli değer taşıyabilecek ortam anahtarı: adın içinde TOKEN, SECRET, PASSWORD, PASSWD, CREDENTIAL, PRIVATE geçiyorsa
/// ya da `_` ile ayrılmış parçalarından biri PASS, PAT, KEY ise (PATH, KEYBOARD gibi adlar parça eşleşmesiyle korunur).
pub fn is_secret_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    const SUBSTR: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "PRIVATE", "API_KEY"];
    const PARTS: &[&str] = &["PASS", "PAT", "KEY", "KEYS"];
    upper == "SSH_AUTH_SOCK" || SUBSTR.iter().any(|s| upper.contains(s)) || upper.split('_').any(|part| PARTS.contains(&part))
}

/// Ajana ve betiklere Slipway'in kendi ortamından geçen markalı değişkenler: kodun `rules::branded_env` ile verdiği
/// adlar (önek toptan değil). Değerleri çoğunlukla `job_env` ve betik çağrıları zaten koyar; ana süreçte varsa geçer.
const BRANDED_NAMES: &[&str] = &["VISUAL_OUT", "VISUAL_ENV", "NODE_BIN", "CONTRACT_DRIFT", "ISSUE", "BASE_BRANCH",
    "BACKEND_CAP_S", "CONTRACT_DRIFT_CAP_S", "BASELINE_TOTAL_S"];

fn branded_allowed(key: &str) -> bool {
    key.strip_prefix("SLIPWAY_").is_some_and(|name| BRANDED_NAMES.contains(&name))
}

const PROXY_KEYS: &[&str] = &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"];

/// Vekil adresinden kullanıcı adı/parolayı (`user:pass@`) ayıklar: `http://u:p@vekil:8080/` → `http://vekil:8080/`.
pub fn strip_proxy_userinfo(value: &str) -> String {
    let (scheme, rest) = match value.find("://") { Some(at) => value.split_at(at + 3), None => ("", value) };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    match authority.rfind('@') { Some(at) => format!("{}{}{}", scheme, &authority[at + 1..], tail), None => value.to_string() }
}

/// Ajan oturumuna (Claude ya da Codex) Slipway'in kendi ortamından geçebilen anahtar mı. Slipway GitLab/YouTrack
/// tokenlarını ayardan ve anahtar zincirinden okur; ortamdaki GITLAB_TOKEN, OPENROUTER_API_KEY, SSH_AUTH_SOCK gibi
/// değerler ajana gerekmez ve sızmamalı. İzinli liste dışındaki her şey düşer; işe özel değerler `job_env`'den gelir.
pub fn agent_env_key_allowed(key: &str, codex: bool) -> bool {
    if is_secret_env_key(key) { return false; }
    // Claude hesabı seçimi: ayar boşsa ve Slipway bu değişkenle açıldıysa aynı hesap kalır. Codex'e Claude ortamı geçmez.
    if key.to_ascii_uppercase().starts_with("CLAUDE") { return !codex && key == "CLAUDE_CONFIG_DIR"; }
    const EXACT: &[&str] = &["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "TERM", "CI", "DOCKER_HOST", "DOCKER_CONFIG",
        "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "no_proxy", "all_proxy",
        "SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS"];
    EXACT.contains(&key) || key.starts_with("LC_") || branded_allowed(key) || (codex && key == "CODEX_HOME")
}

/// `agent_env_key_allowed` süzgecinden geçen ana süreç ortamı.
pub fn inherited_agent_env(vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>, codex: bool) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.into_iter().filter(|(key, _)| key.to_str().is_some_and(|k| agent_env_key_allowed(k, codex)))
        .map(|(key, value)| {
            let proxy = key.to_str().is_some_and(|k| PROXY_KEYS.contains(&k));
            match (proxy, value.to_str()) {
                (true, Some(text)) => { let clean = strip_proxy_userinfo(text); (key, clean.into()) }
                _ => (key, value),
            }
        }).collect()
}

/// Slipway'in koştuğu betik ve araçlar (deps.sh, check.sh, baseline, preflight, bench, docker, colima) depo kodu
/// çalıştırır (ör. ajanın değiştirdiği package.json ile npm install). Ajanla aynı izinli liste: tokenlar, SSH_AUTH_SOCK
/// ve Claude/Codex değişkenleri geçmez. Betikler token istemez: git https kimliği anahtar zincirinden, bench LLM
/// anahtarı SLIPWAY_BENCH_KEY_FILE dosyasından gelir.
pub(crate) fn set_script_env(command: &mut Command, config: &Config, issue_id: &str) {
    command.env_clear();
    for (key, value) in inherited_agent_env(std::env::vars_os(), true).into_iter().filter(|(k, _)| k != "CODEX_HOME") { command.env(key, value); }
    for (key, value) in job_env(config, issue_id) { command.env(key, value); }
    for (key, value) in visual_credentials(config) { command.env(key, value); }
}

/// Ajan sürecinin ortamını sıfırdan kurar: izinli ana süreç değişkenleri, sonra işin ortamı (`job_env`).
pub(crate) fn set_agent_env(command: &mut Command, config: &Config, issue_id: &str, codex: bool) {
    command.env_clear();
    for (key, value) in inherited_agent_env(std::env::vars_os(), codex) { command.env(key, value); }
    for (key, value) in job_env(config, issue_id) {
        if codex && key.starts_with("CLAUDE") { continue; }
        command.env(key, value);
    }
}

/// Ajanın süreç ağacı (R6). CLI kendi süreç grubunda başlar; Bash araçlarının kabukları ayrı gruplarda açıldığı
/// için koşu boyunca 5 sn'de bir CLI'nin altındaki süreçlerin kimliği (`rules::ProcId`) kaydedilir. Kapanışta
/// `rules::kill_plan` ile yalnız bunlara ve bunların kurduğu gruplara TERM, en çok 20 sn sonra KILL gider. Colima/Lima
/// süreçleri hiç hedef olmaz. Kökün kimliği
/// alınamazsa (ps okunamadı, kök kendi grubunun lideri değil) yalnız kök süreç öldürülür.
pub(crate) struct ProcessTree { root: i32, pub(crate) seen: HashSet<ProcId>, pub(crate) last_snapshot: std::time::Instant }

pub(crate) const SNAPSHOT_EVERY: Duration = Duration::from_secs(5);
/// `pytest.sh` TERM'de kendi runner konteynerini ve yığınını indirip kilidini bırakır (`compose down -v` çoğu zaman
/// 5 sn'den uzun); süreçler erken çıkarsa bekleme hemen biter.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(20);

pub(crate) async fn ps_rows() -> Option<Vec<ProcRow>> {
    // Windows'ta `ps` yok: ağaç kaydı tutulmaz, kapanışta `taskkill /T` kökün tüm ağacını kapatır.
    if cfg!(windows) { return None; }
    let mut command = Command::new("/bin/ps");
    command.args(["-A", "-o", "pid=,ppid=,pgid=,stat=,lstart=,comm="]).env("LC_ALL", "C").stdin(Stdio::null()).kill_on_drop(true);
    let output = timeout(Duration::from_secs(5), command.output()).await.ok()?.ok()?;
    if !output.status.success() { return None; }
    Some(parse_ps_rows(&String::from_utf8_lossy(&output.stdout)))
}

fn own_ids() -> (i32, i32) {
    #[cfg(unix)]
    let pgid = unsafe { libc::getpgrp() };
    #[cfg(not(unix))]
    let pgid = 0;
    (std::process::id() as i32, pgid)
}

/// Sinyal yalnız `rules::signal_target_ok` geçen kimliklere: 0, 1, negatif, Slipway'in pid'i ve grubu hiçbir zaman.
fn send_signal(plan: &KillPlan, hard: bool) {
    #[cfg(unix)]
    {
        let (own_pid, own_pgid) = own_ids();
        let signal = if hard { libc::SIGKILL } else { libc::SIGTERM };
        for group in &plan.groups {
            if signal_target_ok(*group, own_pid, own_pgid) { unsafe { libc::killpg(*group, signal); } }
        }
        for pid in &plan.pids {
            if signal_target_ok(*pid, own_pid, own_pgid) { unsafe { libc::kill(*pid, signal); } }
        }
    }
    #[cfg(not(unix))]
    let _ = (plan, hard);
}

impl ProcessTree {
    pub(crate) fn new(root: i32) -> Self { ProcessTree { root, seen: HashSet::new(), last_snapshot: std::time::Instant::now() } }

    /// Güncel tabloyu okur, kökün altındakileri kaydeder. Kök ilk görüntüde kaydedilir ve yalnız Slipway'in çocuğu ve
    /// kendi grubunun lideriyse.
    pub(crate) async fn snapshot(&mut self) -> Option<Vec<ProcRow>> {
        self.last_snapshot = std::time::Instant::now();
        let rows = ps_rows().await?;
        if self.seen.is_empty() && self.root > 1 {
            let (own_pid, own_pgid) = own_ids();
            if let Some(row) = rows.iter().find(|r| r.pid == self.root && r.pgid == self.root && r.ppid == own_pid && r.pgid != own_pgid) {
                self.seen.insert(proc_id(row));
            }
        }
        let tree = tree_ids(&rows, self.root, &self.seen);
        self.seen.extend(tree);
        Some(rows)
    }

    pub(crate) fn root_exited(&self, rows: &[ProcRow]) -> bool {
        rows.iter().find(|r| r.pid == self.root).is_none_or(|r| r.stat.starts_with('Z'))
    }

    pub(crate) fn plan(&self, rows: &[ProcRow]) -> KillPlan {
        let (own_pid, own_pgid) = own_ids();
        kill_plan(rows, self.root, &self.seen, own_pid, own_pgid)
    }

    /// Ajanı ve geride bıraktıklarını kapatır; çocuk henüz toplanmamış olmalı (pid başkasına geçmesin diye).
    /// Dönen sayı kök dışında kapatılan grup/süreç sayısıdır.
    pub(crate) async fn close(&mut self, child: &mut tokio::process::Child) -> usize {
        let mut extra = 0;
        if !self.seen.is_empty() {
            if let Some(rows) = self.snapshot().await {
                let mut plan = self.plan(&rows);
                extra = plan.groups.iter().filter(|g| **g != self.root).count() + plan.pids.len();
                if !plan.is_empty() {
                    send_signal(&plan, false);
                    let started = std::time::Instant::now();
                    while started.elapsed() < TERM_GRACE {
                        sleep(Duration::from_millis(250)).await;
                        match self.snapshot().await { Some(rows) => plan = self.plan(&rows), None => break }
                        if plan.is_empty() { break; }
                    }
                    if !plan.is_empty() { send_signal(&plan, true); }
                }
            }
        }
        #[cfg(windows)]
        kill_tree_windows(self.root).await;
        let _ = child.start_kill();
        extra
    }
}

/// Windows'ta süreç grubu yok: `taskkill /T /F` kökü ve altındaki tüm süreçleri kapatır (kök zaten bittiyse hata yok sayılır).
#[cfg(windows)]
async fn kill_tree_windows(root: i32) {
    if root <= 0 { return; }
    let mut command = Command::new("taskkill");
    command.args(["/T", "/F", "/PID", &root.to_string()]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let _ = timeout(Duration::from_secs(15), command.status()).await;
}

/// `pytest.sh`'in bu worktree için kurduğu `<önek>-<iş>-claude` yığınını kaldırır: projenin etiketini taşıyan
/// konteynerler (runner-run dahil), ağlar ve birimler. Başka projeye dokunulmaz.
pub(crate) async fn teardown_claude_stack(config: &Config, worktree: &Path, log: &mut impl FnMut(String)) {
    let Some(project) = claude_stack_project(config.artifact_prefix(), worktree) else { return };
    let filter = format!("label=com.docker.compose.project={}", project);
    let docker = |args: Vec<String>, seconds: u64| {
        async move {
            let mut command = Command::new("docker");
            set_script_env(&mut command, config, "");
            command.args(&args).stdin(Stdio::null()).kill_on_drop(true);
            match timeout(Duration::from_secs(seconds), command.output()).await {
                Ok(Ok(output)) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).to_string()),
                Ok(Ok(output)) => Err(String::from_utf8_lossy(&output.stderr).trim().chars().take(200).collect::<String>()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("zaman aşımı".to_string()),
            }
        }
    };
    let list = |kind: &str| -> Vec<String> {
        let mut args: Vec<String> = if kind == "container" { vec!["ps".into(), "-aq".into()] } else { vec![kind.into(), "ls".into(), "-q".into()] };
        args.extend(["--filter".into(), filter.clone()]);
        args
    };
    let ids = |text: String| -> Vec<String> { text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect() };
    let containers = match docker(list("container"), 20).await { Ok(text) => ids(text), Err(_) => return };
    let volumes = docker(list("volume"), 20).await.map(ids).unwrap_or_default();
    if containers.is_empty() && volumes.is_empty() { return; }
    log(format!("Claude'un test yığını kaldırılıyor ({}: {} konteyner).", project, containers.len()));
    if !containers.is_empty() {
        let mut args: Vec<String> = vec!["rm".into(), "-f".into()];
        args.extend(containers);
        // `pytest.sh`'in bekçisi aynı anda aynı konteynerleri silebilir; zaten gitmiş olan kusur değil.
        if let Err(e) = docker(args, 90).await {
            if !e.to_lowercase().contains("no such container") { log(format!("Test yığını konteynerleri kaldırılamadı: {}", e)); }
        }
    }
    let networks = docker(list("network"), 20).await.map(ids).unwrap_or_default();
    for (kind, items) in [("network", networks), ("volume", volumes)] {
        if items.is_empty() { continue; }
        let mut args: Vec<String> = vec![kind.into(), "rm".into()];
        args.extend(items);
        let _ = docker(args, 30).await;
    }
}


/// Ajan koşusu worktree'de kaydedilmemiş değişiklik bıraktı mı (yedeğe geçerken uyarı için).
pub(super) async fn has_uncommitted_changes(worktree: &Path) -> bool {
    let mut command = tokio::process::Command::new("git");
    command.arg("-C").arg(worktree).args(["status", "--porcelain"]).env("GIT_TERMINAL_PROMPT", "0").stdin(std::process::Stdio::null()).kill_on_drop(true);
    matches!(tokio::time::timeout(std::time::Duration::from_secs(20), command.output()).await,
        Ok(Ok(out)) if out.status.success() && !out.stdout.iter().all(u8::is_ascii_whitespace))
}


#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn secret_names_are_blocked_by_substring_or_part() {
        for key in ["GITLAB_TOKEN", "AWS_SECRET_ACCESS_KEY", "DB_PASSWORD", "A11Y_PASSWORD", "MYSQL_PASSWD", "SMTP_PASS", "GH_PAT", "STRIPE_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS", "SSH_PRIVATE", "OPENAI_API_KEY", "SSH_AUTH_SOCK", "SIGNING_KEYS"] {
            assert!(is_secret_env_key(key), "{key}");
            assert!(!agent_env_key_allowed(key, false) && !agent_env_key_allowed(key, true), "{key}");
        }
        for key in ["PATH", "HOME", "LANG", "TERM", "KEYBOARD_LAYOUT", "PASSAGE", "PATTERN"] { assert!(!is_secret_env_key(key), "{key}"); }
    }

    #[test]
    fn branded_prefix_is_an_explicit_list_not_a_wildcard() {
        for key in ["SLIPWAY_VISUAL_OUT", "SLIPWAY_VISUAL_ENV", "SLIPWAY_NODE_BIN", "SLIPWAY_ISSUE", "SLIPWAY_BASE_BRANCH", "SLIPWAY_BACKEND_CAP_S"] {
            assert!(agent_env_key_allowed(key, false), "{key}");
        }
        for key in ["SLIPWAY_ANYTHING", "SLIPWAY_BENCH_KEY_FILE", "SLIPWAY_CLEANUP_MRS", "SLIPWAY_DUMP_DASHBOARD", "A11Y_USER", "A11Y_PASSWORD",
            "SLIPWAY_GITLAB_TOKEN", "OTHER_VISUAL_OUT"] {
            assert!(!agent_env_key_allowed(key, false) && !agent_env_key_allowed(key, true), "{key}");
        }
    }

    #[test]
    fn proxy_userinfo_is_stripped() {
        assert_eq!(strip_proxy_userinfo("http://kullanici:parola@vekil.local:8080/"), "http://vekil.local:8080/");
        assert_eq!(strip_proxy_userinfo("socks5://u@10.0.0.1:1080"), "socks5://10.0.0.1:1080");
        assert_eq!(strip_proxy_userinfo("u:p@vekil:3128"), "vekil:3128");
        assert_eq!(strip_proxy_userinfo("http://vekil:3128"), "http://vekil:3128");
        let vars = vec![("HTTPS_PROXY".into(), "http://u:p@v:1/".into()), ("https_proxy".into(), "http://a:b@w:2".into()), ("NO_PROXY".into(), "x@y".into())];
        let out: Vec<(String, String)> = inherited_agent_env(vars, false).into_iter().map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap())).collect();
        assert!(out.contains(&("HTTPS_PROXY".into(), "http://v:1/".into())) && out.contains(&("https_proxy".into(), "http://w:2".into())));
        assert!(out.contains(&("NO_PROXY".into(), "x@y".into())), "NO_PROXY bir adres değil, dokunulmaz");
    }

    #[test]
    fn visual_credentials_go_to_scripts_not_to_agent_job_env() {
        let dir = std::env::temp_dir().join(format!("slipway-visual-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("visual.env");
        std::fs::write(&file, "A11Y_USER=test\nexport A11Y_PASSWORD='gizli'\n").unwrap();
        let mut config = Config::default();
        config.workspace.visual_env_file = file.to_string_lossy().into_owned();
        let job = job_env(&config, "ABC-1");
        assert!(!job.iter().any(|(k, _)| k.starts_with("A11Y_")), "ajan ortamına kimlik girmez");
        assert!(job.iter().any(|(k, v)| k == "SLIPWAY_VISUAL_ENV" && *v == file.to_string_lossy()), "visual.sh dosyayı buradan okur");
        let creds = visual_credentials(&config);
        assert!(creds.contains(&("A11Y_USER".into(), "test".into())) && creds.contains(&("A11Y_PASSWORD".into(), "gizli".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
