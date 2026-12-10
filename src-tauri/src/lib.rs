mod agent;
mod claude;
mod codex;
mod gitlab;
mod jira;
mod github;
mod domain;
mod model;
mod platform;
mod prompts;
mod profile;
mod providers;
mod rules;
mod setup;
mod youtrack;

#[cfg(test)]
#[path = "../tests/characterization/mod.rs"]
mod characterization;

use chrono::Utc;
use agent::{AgentRun as ClaudeRun, AgentOutcome, SessionMode, ToolProfile};
#[cfg(test)]
use codex::codex_usage_from_sessions;
#[cfg(test)]
use gitlab::GitLab;
use providers::{CodeHost, IssueTracker, NewChange};
#[cfg(test)]
use youtrack::{field, valid_issue_id};
use domain::{CiStatus, CrState, CheckJob, HostError, HostErrorKind, Mergeable, CheckCreateError};
use model::*;
use rules::*;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
};
use tauri::{Emitter, Manager, State};

/// Uygulama Wry ile koşar; testler akışı pencere açmadan `tauri::test` sahte çalışma zamanıyla sürer.
#[cfg(not(test))]
type Rt = tauri::Wry;
#[cfg(test)]
type Rt = tauri::test::MockRuntime;
type AppHandle = tauri::AppHandle<Rt>;
use tokio::{process::Command, time::{sleep, timeout, Duration}};
use uuid::Uuid;

/// Anahtarlık servis adı (paket kimliğiyle aynı).
const SERVICE: &str = "dev.slipway.app";
/// İzleyici ve kod barındırma API'lerine giden istemci kimliği: tarayıcı taklidi değil, ürün adı ve sürüm.
const USER_AGENT: &str = concat!("Slipway/", env!("CARGO_PKG_VERSION"));
const TRACE_CHARS: usize = 6000;

/// Bir sonraki Claude turunun sebebi (kalıcı değil; uygulama kapanırsa `resume` istemi kullanılır).
#[derive(Clone)]
enum FixKind {
    Checks(CheckSummary, Vec<FailedTest>),
    Unlisted(Vec<String>, Vec<String>),
    Review(ReviewVerdict),
    Conflict(Vec<String>),
    Ci(PipelineInfo, Vec<(FailedJob, String)>),
    Resume(String),
    Rework(String),
    /// Migration numarası başka dalda alınmış: çakışan yollar ve sıradaki boş numara.
    Migration(Vec<String>, Option<u32>),
    /// Karar kaydı numarası (D-NNN) master'da ya da başka dalda alınmış: çakışan yollar ve sıradaki boş numara.
    Decision(Vec<String>, Option<u32>),
    /// Benchmark ölçümünde gerileme: vaka/tur özeti.
    Bench(String),
    /// Rapor kabul edilmedi: kabul ölçütü çizelgesi ya da yeni testlerin koşu kanıtı eksik.
    Completeness(Vec<String>),
    /// Kullanıcı bölme önerisine "tek parça devam" dedi: tam kodlama istemi, büyük iş kapısı olmadan.
    Unsplit,
}

struct Core {
    data_dir: PathBuf,
    config: Mutex<Config>,
    issues: Mutex<Vec<Issue>>,
    jobs: Mutex<Vec<Job>>,
    known_ids: Mutex<HashSet<String>>,
    initialized: AtomicBool,
    active: Mutex<HashSet<String>>,
    /// Slot bekleyenler geliş sırasıyla: `--retry` sırası korunur, bağımlı iş öndekini geçmez.
    slot_queue: Mutex<std::collections::VecDeque<String>>,
    cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    pending_fix: Mutex<HashMap<String, FixKind>>,
    /// Anahtar zinciri her panoda okunmasın: token varlığı önbellekte (kayıt/kurulumda tazelenir).
    has_tracker_token: AtomicBool,
    has_host_token: AtomicBool,
    /// Bu uygulama koşusunda job yeniden koşturma yetkisi reddedildi; tam pipeline yolu kullanılır.
    host_job_retry_no_permission: AtomicBool,
    /// Token varlığı açılışta arka planda okundu (anahtar zinciri onayı bekleyebilir). Okunmadan "token eksik" denmez.
    tokens_checked: AtomicBool,
    /// Açılış temizliği (artık süreçler, bench yığını) bitti; kesilen işler ancak sonra sürer (`rules::boot_blocks_resume`).
    boot_done: AtomicBool,
    /// Taban güncellemesi ağacı değiştirdi: kontroller tekrar koşar, inceleme atlanır.
    resynced: Mutex<HashSet<String>>,
    /// Bu oturumda kapanış durumu denenmiş işler: reddedilen geçiş her eşitlemede tekrarlanmaz.
    done_attempted: Mutex<HashSet<String>>,
    /// `keep_open_issues` işlerinde geri açılmış birleşik MR'lar (`ABC-780!364`) ve açılış sayısı; state.json'da kalıcı.
    reopened_mrs: Mutex<HashMap<String, u32>>,
    /// Codex kullanım sınırının kalkacağı an (RFC 3339); state.json'da kalıcı. Sürerken Codex aşamaları Claude ile koşar.
    codex_limited_until: Mutex<Option<String>>,
    /// Onaylanmış depo profilleri (dosya yolu → SHA-256); state.json'da kalıcı.
    approved_profiles: Mutex<HashMap<String, String>>,
    /// Açık tutulan işin MR'ının birleşmiş göründüğü ilk an (`ABC-780!364`); CI'ın Testing geçişi için bekleme süresi.
    merged_seen: Mutex<HashMap<String, std::time::Instant>>,
    /// Bu koşuda altyapı onarımı (ön kontrol + tek yineleme) kullanılmış işler; ikinci altyapı hatası işi durdurur.
    infra_retried: Mutex<HashSet<String>>,
    /// Ön kontrolü az önce (Claude ortam engeli yolunda) koşmuş işler: hemen ardından gelen kod turunda tekrarlanmaz.
    preflight_fresh: Mutex<HashSet<String>>,
    /// İş akıştayken bilgisayarı uyanık tutan engel (`platform::SleepGuard`: caffeinate, systemd-inhibit ya da Win32).
    sleep_guard: Mutex<Option<platform::SleepGuard>>,
    /// state.json açılışta okunup çözümlendi; değilse kalıntı temizliği hiçbir şey silmez (iş kayıtları eksik olabilir).
    state_ok: bool,
    /// Son kalıntı temizliği ya da önizlemesi (arayüz).
    last_cleanup: Mutex<Option<CleanupSummary>>,
    /// Son kendiliğinden süpürme (açılışta ve günde bir).
    last_sweep: Mutex<Option<std::time::Instant>>,
    /// Bu oturumda MR'ı kapandığı için temizliği denenmiş işler: her eşitlemede yeniden denenmez (günlük süpürme dener).
    cleanup_tried: Mutex<HashSet<String>>,
    /// Git kaydı kayıp worktree uyarısının iş başına son yazıldığı an (günde en çok bir kez, `rules::orphan_warning_due`).
    orphan_warned: Mutex<HashMap<String, chrono::DateTime<Utc>>>,
    /// Bu oturumda YouTrack eşitlemesi en az bir kez başardı (`issues` güncel liste); iş arşivi ancak sonra koşar.
    issues_synced: AtomicBool,
    phase_history: Mutex<Vec<PhaseDuration>>,
    client: reqwest::Client,
    /// İş takip ve kod barındırma sağlayıcıları; ayar kaydında yeniden kurulur (`providers::Providers`).
    providers: providers::Providers,
}

impl Core {
    fn tracker(&self, config: &Config) -> Result<Arc<dyn IssueTracker>, String> { self.providers.tracker(&self.client, config) }
    fn host(&self, config: &Config) -> Result<Arc<dyn CodeHost>, String> { self.providers.host(&self.client, config) }
}

// ── Dosya, kasa, kurulum ──────────────────────────────────────────────────

fn read_json<T: for<'de> serde::Deserialize<'de> + Default>(path: &Path) -> T {
    fs::read(path).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default()
}

/// Her yazım kendi geçici dosyasını kullanır: aynı anda iki yazım birbirinin yarım dosyasını yerine koyamaz.
static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn save_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let temp = path.with_extension(format!("tmp-{}-{}", std::process::id(), SAVE_SEQ.fetch_add(1, Ordering::SeqCst)));
    if let Err(error) = fs::write(&temp, bytes) { let _ = fs::remove_file(&temp); return Err(error.to_string()); }
    fs::rename(&temp, path).map_err(|e| { let _ = fs::remove_file(&temp); e.to_string() })
}

/// state.json yazımları sırayla: kayıtların anlık görüntüsü ve yazımı bu kilit altında. Arşivleme de bunu tutar; böylece
/// arşivden önce alınmış eski bir görüntü arşivden sonra yazılıp taşınan işleri geri getiremez.
/// Kilit sırası: STATE_SAVE, sonra known_ids, sonra jobs.
static STATE_SAVE: Mutex<()> = Mutex::new(());

/// Satırları dosyanın sonuna ekler ve diske yazılmasını bekler. Dosya yarım satırla bitiyorsa (önceki yazım kesildi)
/// önce satır sonu eklenir; yarım satır kendi satırında kalır, yeni satırlar bozulmaz.
fn append_lines(path: &Path, text: &str) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = fs::OpenOptions::new().create(true).read(true).append(true).open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let mut out = String::new();
    if len > 0 {
        let mut last = [0u8; 1];
        file.seek(SeekFrom::Start(len - 1)).map_err(|e| e.to_string())?;
        file.read_exact(&mut last).map_err(|e| e.to_string())?;
        if last[0] != b'\n' { out.push('\n'); }
    }
    out.push_str(text);
    file.write_all(out.as_bytes()).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}

fn secret(name: &str) -> Result<String, String> { secret_in(SERVICE, name) }

fn secret_in(service: &str, name: &str) -> Result<String, String> {
    keyring::Entry::new(service, name).map_err(|e| e.to_string())?.get_password().map_err(|e| e.to_string())
}

fn put_secret(name: &str, value: &str) -> Result<(), String> {
    keyring::Entry::new(SERVICE, name).map_err(|e| e.to_string())?.set_password(value).map_err(|e| e.to_string())
}

/// Yalnız `--provision-env` ile koşar ve setup içinde, ana iş parçacığındadır (ayar dosyası okunmadan önce yazılmalı).
/// Yeni derlemede anahtar zinciri yazım onayı sorarsa pencere onay verilene dek beyaz kalabilir; bu bayrak kurulum
/// betiği içindir, günlük açılışta kullanılmaz.
/// Belirteç bağı göçü: kayıtlı ayarda bağ yoksa kayıtlı (tür, köken) ile bağlanır ve config.json yazılır. Ayar dosyası
/// yoksa (yeni kurulum) bağ kurulmaz: kasada eski bir belirteç kalmışsa da yeniden girilene dek kullanılmaz.
fn bind_existing_tokens(path: &Path, config: &mut Config) {
    if !path.is_file() || !providers::bind_tokens_if_missing(config) { return; }
    if let Err(error) = save_json(path, config) { eprintln!("Belirteç bağı config.json'a yazılamadı (bellekte geçerli): {error}"); }
}

fn provision_from_env(data_dir: &Path) -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let Some(position) = args.iter().position(|arg| arg == "--provision-env") else { return Ok(()); };
    let env_path = args.get(position + 1).ok_or("--provision-env için dosya yolu gerekli.")?;
    let settings_position = args.iter().position(|arg| arg == "--setup-config").ok_or("--setup-config için ayar dosyası gerekli.")?;
    let settings_path = args.get(settings_position + 1).ok_or("Ayar dosyası yolu gerekli.")?;
    // Kurulum ayar dosyası eski (v1) ya da yeni (v2) biçimde olabilir; her durumda v2 yazılır.
    let raw: Value = serde_json::from_slice(&fs::read(settings_path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let (mut config, _) = model::parse_config(raw)?;
    let variables: HashMap<String, String> = fs::read_to_string(env_path).map_err(|e| e.to_string())?
        .lines().filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_string(), value.trim().trim_matches('"').trim_matches('\'').to_string()))
        .collect();
    // Yeni adlar (TRACKER_*, HOST_*) önce, yoksa eski adlar (YOUTRACK_*, GITLAB_*).
    let variable = |name: &str, legacy: &str| [name, legacy].iter().find_map(|key| variables.get(*key).filter(|value| !value.is_empty()).cloned())
        .ok_or_else(|| format!("{} (ya da {}) .env dosyasında yok.", name, legacy));
    config.load_profile()?;
    config.tracker.url = clean_url(&variable("TRACKER_URL", "YOUTRACK_URL")?)?;
    config.host.url = clean_url(&variable("HOST_URL", "GITLAB_URL")?)?;
    config.tracker.token_origin = providers::token_binding(&config.tracker.kind, &config.tracker.url)?;
    config.host.token_origin = providers::token_binding(&config.host.kind, &config.host.url)?;
    providers::save_tracker_token(&variable("TRACKER_TOKEN", "YOUTRACK_TOKEN")?)?;
    providers::save_host_token(&variable("HOST_TOKEN", "GITLAB_TOKEN")?)?;
    save_json(&data_dir.join("config.json"), &config)?;
    Ok(())
}

// ── Durum yayını ──────────────────────────────────────────────────────────

fn snapshot(core: &Core) -> Dashboard {
    let config = core.config.lock().unwrap().clone();
    let history = core.phase_history.lock().unwrap().clone();
    let queue: Vec<String> = core.slot_queue.lock().unwrap().iter().cloned().collect();
    let active = core.active.lock().unwrap().clone();
    let codex_until = core.codex_limited_until.lock().unwrap().clone()
        .filter(|t| agent::codex_limit_active(Some(t), Utc::now()));
    let mut jobs: Vec<Job> = core.jobs.lock().unwrap().iter().map(ui_job).collect();
    for job in jobs.iter_mut().filter(|j| j.status == WAITING_LIMIT && j.retry_at.is_none()) {
        job.retry_at = codex_until.clone();
    }
    estimate_jobs(&mut jobs, &queue, &active, &history, &config, Utc::now());
    Dashboard {
        config,
        issues: core.issues.lock().unwrap().clone(),
        jobs,
        has_tracker_token: core.has_tracker_token.load(Ordering::SeqCst),
        has_host_token: core.has_host_token.load(Ordering::SeqCst),
        tokens_checked: core.tokens_checked.load(Ordering::SeqCst),
        initialized: core.initialized.load(Ordering::SeqCst),
        last_cleanup: core.last_cleanup.lock().unwrap().clone(),
        codex_limited_until: codex_until,
        profile_approval: pending_profile_approval(core, &core.config.lock().unwrap()),
    }
}

/// Depodan okunan profil onaylanmamışsa (ilk kez görüldü ya da içeriği değişti) onay özeti. Yerleşik profil ve yalnız
/// yerel `profile_path` dosyası onay istemez.
fn pending_profile_approval(core: &Core, config: &Config) -> Option<profile::ProfileApproval> {
    let summary = config.profile().approval_summary()?;
    let approved = core.approved_profiles.lock().unwrap().get(&summary.path).is_some_and(|d| *d == summary.digest);
    (!approved).then_some(summary)
}

fn profile_approval_error(pending: &profile::ProfileApproval) -> String {
    let mut lines = vec![format!("Proje profili değişti, onaylayın ({}).", pending.path)];
    if !pending.scripts.is_empty() { lines.push(format!("Çalıştırılacak betikler: {}.", pending.scripts.join(", "))); }
    if !pending.deny_extra.is_empty() { lines.push(format!("Ek yasaklar: {}.", pending.deny_extra.join(", "))); }
    lines.push("Onaydan sonra \"Kaldığı yerden devam et\" ile sürdürün.".into());
    stop(stop_reason::PROFILE_APPROVAL, lines.join(" "))
}

/// Arayüzdeki "Profili onayla" düğmesi: gösterilen karma hâlâ geçerliyse onay kaydedilir.
#[tauri::command]
fn approve_profile(app: AppHandle, core: State<'_, Arc<Core>>, digest: String) -> Result<Dashboard, String> {
    let config = core.config.lock().unwrap().clone();
    let summary = config.profile().approval_summary().ok_or("Onay gerektiren bir depo profili yok.")?;
    if summary.digest != digest { return Err("Proje profili onay penceresi açıkken yeniden değişti; yeni hâlini gözden geçirin.".into()); }
    core.approved_profiles.lock().unwrap().insert(summary.path, summary.digest);
    persist(&core)?;
    emit_dashboard(&app, &core);
    Ok(snapshot(&core))
}

/// Arayüze giden iş kaydı: bitmiş işlerin günlüğü kısaltılır ve kanıt dökümü gönderilmez (tamamı state.json'da).
/// Tam kayıtlar her günlük satırında gönderilirse pano büyür ve WebView belleği tükenebilir.
fn ui_job(job: &Job) -> Job {
    let mut job = job.clone();
    // Süren işler de panoyu büyütebilir; uzun oturumlarda WebView belleği şişmesin diye kısaltılır.
    // Kanıt dökümünü arayüz hiç göstermiyor; günlük süren işte son 80, biten işte son 40 satır, satır başı 600 karakter.
    job.evidence.clear();
    let keep = if matches!(job.status.as_str(), "done" | "closed") { 40 } else { 80 };
    if job.logs.len() > keep { let hidden = job.logs.len() - keep; job.logs.drain(0..hidden); job.logs.insert(0, format!("… {} eski satır gizlendi", hidden)); }
    for line in job.logs.iter_mut() { if line.chars().count() > 600 { *line = format!("{}…", line.chars().take(600).collect::<String>()); } }
    job
}

fn persist(core: &Core) -> Result<(), String> {
    let _save = STATE_SAVE.lock().unwrap_or_else(|e| e.into_inner());
    save_json(&core.data_dir.join("state.json"), &Persisted {
        initialized: core.initialized.load(Ordering::SeqCst),
        known_ids: core.known_ids.lock().unwrap().clone(),
        jobs: core.jobs.lock().unwrap().clone(),
        reopened_mrs: core.reopened_mrs.lock().unwrap().clone(),
        codex_limited_until: core.codex_limited_until.lock().unwrap().clone(),
        approved_profiles: core.approved_profiles.lock().unwrap().clone(),
    })
}

static UI_DIRTY: AtomicBool = AtomicBool::new(false);
static UI_LAST_EMIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const UI_EMIT_GAP_MS: u64 = 1500;

fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

/// Durum her değişimde diske yazılır; arayüze gönderim en çok 500 ms'de bir yapılır, aradaki değişiklikler
/// `flush_ui` ile toplu gider. Claude çıktı akarken her satırda pano gönderilmesi WebView'i çökertiyordu.
fn publish(app: &AppHandle, core: &Core) {
    let _ = persist(core);
    if now_ms().saturating_sub(UI_LAST_EMIT_MS.load(Ordering::SeqCst)) < UI_EMIT_GAP_MS { UI_DIRTY.store(true, Ordering::SeqCst); return; }
    emit_dashboard(app, core);
}

fn flush_ui(app: &AppHandle, core: &Core) {
    if UI_DIRTY.swap(false, Ordering::SeqCst) { emit_dashboard(app, core); }
}

fn emit_dashboard(app: &AppHandle, core: &Core) {
    UI_LAST_EMIT_MS.store(now_ms(), Ordering::SeqCst);
    UI_DIRTY.store(false, Ordering::SeqCst);
    let dashboard = snapshot(core);
    // `SLIPWAY_DUMP_DASHBOARD=/yol/pano.json`: arayüze giden veriyi dosyaya da yaz
    // (ekran doğrulaması için).
    if let Some(path) = rules::branded_var("DUMP_DASHBOARD", |k| std::env::var(k).ok()) {
        if let Ok(text) = serde_json::to_string(&dashboard) { let _ = std::fs::write(path, text); }
    }
    let _ = app.emit("dashboard", dashboard);
}

fn with_job<R>(core: &Core, job_id: &str, f: impl FnOnce(&mut Job) -> R) -> Option<R> {
    // keep_awake_tick da config → jobs sırasını kullanır.
    let config = core.config.lock().unwrap().clone();
    let mut jobs = core.jobs.lock().unwrap();
    let job = jobs.iter_mut().find(|job| job.id == job_id)?;
    let now = Utc::now();
    let previous = job.status.clone();
    job.updated_at = now.to_rfc3339();
    let result = f(job);
    let sample = if job.status != previous {
        let mut history = core.phase_history.lock().unwrap();
        let sample = note_phase_change(job, &previous, &history, &config, now);
        if let Some(duration) = sample.as_ref().filter(|d| d.completed && d.duration_secs > 0) {
            // Yeni gerçek kontrol örnekleri varsa eski kümülatif ortalamalar kullanılmaz.
            if duration.phase == "checking_local" { history.retain(|d| !d.started_at.is_empty()); }
            history.push(duration.clone());
        }
        sample.map(|duration| json!({ "kind": "phase_duration", "at": now.to_rfc3339(),
            "issue": job.issue_id, "job_id": job.id, "duration": duration }))
    } else { None };
    drop(jobs);
    if let Some(sample) = sample {
        let _write = METRICS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        let _ = append_lines(&core.data_dir.join("metrics.jsonl"), &format!("{}\n", sample));
    }
    Some(result)
}

fn job_copy(core: &Core, job_id: &str) -> Option<Job> {
    core.jobs.lock().unwrap().iter().find(|job| job.id == job_id).cloned()
}

fn update_job(app: &AppHandle, core: &Core, job_id: &str, status: &str, message: impl Into<String>) {
    let message = message.into();
    with_job(core, job_id, |job| { job.status = status.into(); job.message = message; });
    publish(app, core);
}

/// Thread kimliği ilk olayda kalıcılaşır; iptal/hata yolunda da devam edilebilir.
async fn run_agent(context: (&AppHandle, &Core, &str), config: &Config, worktree: &Path,
    run: &mut ClaudeRun, cancel: &AtomicBool, log: impl FnMut(String) + Send) -> Result<AgentOutcome, String> {
    let (app, core, job_id) = context;
    let coding = run.tools == ToolProfile::Coding;
    let limit_before = core.codex_limited_until.lock().unwrap().clone();
    let result = agent::run_agent(config, worktree, run, cancel, log, |id| {
        with_job(core, job_id, |job| {
            if coding { job.session_id = id.into(); job.session_started = true; }
            else if !job.review_session_ids.iter().any(|old| old == id) { job.review_session_ids.push(id.into()); }
        });
        publish(app, core);
    }, &core.codex_limited_until).await;
    // Codex sınırı yeni kaydedildiyse state.json'a ve göstergeye yansısın.
    if *core.codex_limited_until.lock().unwrap() != limit_before { publish(app, core); }
    result
}

/// Ajan oturumunun maliyetini ve tur sayısını işin ölçümüne ekler.
fn note_claude(core: &Core, job_id: &str, outcome: &AgentOutcome) {
    with_job(core, job_id, |job| {
        job.metrics.claude_runs += 1;
        job.metrics.claude_turns += outcome.num_turns;
        job.metrics.claude_cost_usd += outcome.cost_usd;
    });
}

/// İş bitti ya da durdu: ölçüm satırı `metrics.jsonl`'a eklenir. Yazılamazsa iş etkilenmez.
static METRICS_WRITE: Mutex<()> = Mutex::new(());

fn write_metrics(core: &Core, job_id: &str, outcome: &str) {
    let Some(job) = job_copy(core, job_id) else { return };
    let line = metrics_line(&job, outcome, Utc::now());
    let path = core.data_dir.join("metrics.jsonl");
    let _write = METRICS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let _ = append_lines(&path, &format!("{}\n", line));
}

fn append_log(app: &AppHandle, core: &Core, job_id: &str, line: String) {
    with_job(core, job_id, |job| {
        job.logs.push(line.chars().take(2000).collect());
        if job.logs.len() > 300 { job.logs.drain(0..job.logs.len() - 300); }
    });
    publish(app, core);
}

fn clean_url(value: &str) -> Result<String, String> {
    let value = value.trim().trim_end_matches('/');
    if !value.starts_with("https://") { return Err("Sunucu URL'si https:// ile başlamalı.".into()); }
    Ok(value.into())
}

fn ready(config: &Config, core: &Core) -> bool {
    !config.tracker.url.is_empty() && !config.host.url.is_empty() &&
    !config.host.repo.is_empty() && !config.tracker.project.is_empty() &&
    !config.workspace.repo_path.is_empty() && !config.workspace.workspace_root.is_empty() &&
    (!config.workspace.check_script.is_empty() || !config.workspace.test_command.is_empty()) &&
    !config.workspace.author_name.is_empty() && !config.workspace.author_email.is_empty() &&
    core.has_tracker_token.load(Ordering::SeqCst) && core.has_host_token.load(Ordering::SeqCst)
}

/// `ready` false iken verilecek hata: açılışta anahtar zinciri henüz okunmadıysa ayarlar eksik denmez.
fn not_ready_error(core: &Core, missing: &str) -> String {
    if core.tokens_checked.load(Ordering::SeqCst) { missing.into() } else { "Tokenlar anahtar zincirinden okunuyor; biraz sonra yeniden deneyin.".into() }
}

fn valid_ref(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.starts_with('/') &&
    !value.ends_with('/') && !value.ends_with('.') && !value.contains("..") &&
    !value.contains("@{") && !value.chars().any(|c| c.is_whitespace() || "~^:?*[\\".contains(c))
}

fn checks_dir(config: &Config) -> String {
    if config.check_script_path().trim().is_empty() { return String::new(); }
    Path::new(config.check_script_path().trim()).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()
}

/// Kontrol klasöründeki profil betiği (`checks.preflight`, `bench.script`): göreli, `..` içermeyen ve kanonik yolu
/// kontrol klasörünün altında kalan bir dosya olmalı (`profile::contained_path`).
fn checks_script(config: &Config, name: &str) -> Result<PathBuf, String> {
    let dir = checks_dir(config);
    if dir.is_empty() { return Err("Kontrol klasörü tanımlı değil".into()); }
    profile::contained_path(Path::new(&dir), name)
}

fn bench_script(config: &Config) -> Result<PathBuf, String> {
    checks_script(config, &config.profile().bench.as_ref().ok_or("Benchmark profile disabled")?.script)
}

// ── Tauri komutları ───────────────────────────────────────────────────────

#[tauri::command]
fn get_dashboard(core: State<'_, Arc<Core>>) -> Dashboard { snapshot(&core) }

/// Arayüz betiği çalışmaya başladı; açılış nöbeti (`rules::ui_boot_reload_due`) sayfayı yeniden yüklemez.
static UI_READY: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn ui_ready() { UI_READY.store(true, Ordering::SeqCst); }

#[tauri::command]
fn save_settings(app: AppHandle, core: State<'_, Arc<Core>>, mut config: Config,
    tracker_token: Option<String>, host_token: Option<String>) -> Result<Dashboard, String> {
    config.schema_version = model::CONFIG_SCHEMA_VERSION;
    config.profile_path = config.profile_path.trim().into();
    config.tracker.url = clean_url(&config.tracker.url)?;
    if config.host.kind == model::HostKind::GitHub && config.host.url.trim().is_empty() { config.host.url = "https://github.com".into(); }
    config.host.url = clean_url(&config.host.url)?;
    if config.host.repo.trim().is_empty() || config.tracker.project.trim().is_empty() {
        return Err("Proje eşleştirmesi gerekli.".into());
    }
    config.tracker.email = config.tracker.email.trim().into();
    if config.tracker.kind == TrackerKind::JiraCloud && !config.tracker.email.contains('@') {
        return Err("Jira Cloud için hesap e-postası gerekli.".into());
    }
    if !valid_ref(&config.workspace.base_branch) { return Err("Geçersiz hedef branch adı.".into()); }
    if config.workspace.author_name.trim().is_empty() || !config.workspace.author_email.contains('@') {
        return Err("Commit için ad ve geçerli e-posta gerekli.".into());
    }
    if !Path::new(&config.workspace.repo_path).is_dir() { return Err("Yerel depo klasörü bulunamadı.".into()); }
    // Profil serileştirilmez; kayıtta depodaki ve yerel profil yeniden okunur (hatalı profil ayarı kaydettirmez).
    config.load_profile()?;
    fs::create_dir_all(&config.workspace.workspace_root).map_err(|e| e.to_string())?;
    let repo = fs::canonicalize(&config.workspace.repo_path).map_err(|e| e.to_string())?;
    let workspaces = fs::canonicalize(&config.workspace.workspace_root).map_err(|e| e.to_string())?;
    if workspaces.starts_with(repo) { return Err("Worktree klasörü Git deposunun içinde olamaz.".into()); }
    if !config.check_script_path().trim().is_empty() && !Path::new(config.check_script_path().trim()).is_file() {
        return Err("Kontrol betiği bulunamadı.".into());
    }
    let home = platform::home_string();
    if let Some(dir) = rules::claude_config_dir(&config.agent.backends.claude.config_dir, &home) {
        if config.agent.backend == "claude" && !Path::new(&dir).is_dir() { return Err(format!("Claude oturum klasörü bulunamadı: {}", dir)); }
    }
    if !config.check_script_path().trim().is_empty() { platform::require_bash()?; }
    if !config.workspace.node_bin_dir.trim().is_empty() && !Path::new(config.workspace.node_bin_dir.trim()).join(platform::exe("node")).exists() {
        return Err("Node klasöründe `node` yok.".into());
    }
    if config.check_script_path().trim().is_empty() && config.workspace.test_command.trim().is_empty() {
        return Err("Kontrol betiği ya da yedek test komutu gerekli.".into());
    }
    for ids in [&mut config.host.reviewers, &mut config.host.assignees] {
        *ids = ids.iter().map(|id| id.trim().to_string()).filter(|id| !id.is_empty()).collect();
        if config.host.kind == model::HostKind::GitHub { for id in ids.iter_mut() { *id = id.trim_start_matches('@').to_string(); } }
    }
    if config.host.reviewers.is_empty() || config.host.assignees.is_empty() { return Err("İnceleyen ve atanan kullanıcı kimlikleri gerekli.".into()); }
    if config.host.kind == model::HostKind::GitLab && config.host.reviewers.iter().chain(&config.host.assignees).any(|id| id.parse::<u64>().is_err()) {
        return Err("GitLab kullanıcı kimlikleri sayı olmalı.".into());
    }
    if config.host.kind == model::HostKind::GitHub {
        config.host.repo = config.host.repo.trim().trim_matches('/').to_string();
        if config.host.repo.split('/').filter(|part| !part.is_empty()).count() != 2 { return Err("GitHub deposu sahip/depo biçiminde olmalı.".into()); }
        if !config.host.reviewers.iter().all(|id| github::valid_reviewer(id)) || !config.host.assignees.iter().all(|id| github::valid_login(id)) {
            return Err("GitHub kullanıcı adları geçersiz (inceleyen: kullanıcı ya da kurum/ekip, atanan: kullanıcı).".into());
        }
    }
    if config.flow.poll_seconds < 30 { config.flow.poll_seconds = 30; }
    config.flow.max_fix_rounds = config.flow.max_fix_rounds.clamp(0, 10);
    config.flow.max_review_rounds = config.flow.max_review_rounds.clamp(0, 10);
    config.flow.max_ci_rounds = config.flow.max_ci_rounds.clamp(0, 10);
    if config.agent.max_turns < 10 { config.agent.max_turns = 10; }
    if config.agent.timeout_minutes < 5 { config.agent.timeout_minutes = 5; }
    if config.flow.check_timeout_minutes < 5 { config.flow.check_timeout_minutes = 5; }
    if config.flow.pipeline_wait_minutes < 5 { config.flow.pipeline_wait_minutes = 5; }
    config.tracker.eligible_types = config.tracker.eligible_types.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    if config.tracker.eligible_types.is_empty() { config.tracker.eligible_types = Config::default().tracker.eligible_types; }
    agent::backend(&config)?;
    config.agent.fallback = config.agent.fallback.iter().map(|b| b.trim().to_string()).filter(|b| !b.is_empty()).collect();
    agent::configured_chain(&agent::builtin_registry(), &config)?;
    if !matches!(config.agent.backends.codex.sandbox.as_str(), "read-only" | "workspace-write") { return Err("Codex sandbox read-only veya workspace-write olmalı.".into()); }
    let defaults = Config::default();
    if config.agent.backends.codex.path.trim().is_empty() { config.agent.backends.codex.path = defaults.agent.backends.codex.path; }
    if config.agent.backends.codex.model.trim().is_empty() { config.agent.backends.codex.model = defaults.agent.backends.codex.model; }
    if config.agent.backends.codex.review_model.trim().is_empty() { config.agent.backends.codex.review_model = defaults.agent.backends.codex.review_model; }
    if config.agent.backends.codex.effort.trim().is_empty() { config.agent.backends.codex.effort = defaults.agent.backends.codex.effort; }
    if config.agent.backends.claude.path.trim().is_empty() { config.agent.backends.claude.path = "claude".into(); }
    if config.agent.backends.gemini.path.trim().is_empty() { config.agent.backends.gemini.path = defaults.agent.backends.gemini.path.clone(); }
    if config.agent.backends.opencode.path.trim().is_empty() { config.agent.backends.opencode.path = defaults.agent.backends.opencode.path.clone(); }
    // Belirteç bağı: arayüzden gelen `token_origin` yok sayılır. Belirteç girilmediyse kayıtlı bağ kalır ve hedef
    // (tür, köken) ondan farklıysa kayıt reddedilir; kasadaki belirteç başka sunucuya gitmez.
    let (tracker_token, host_token) = (tracker_token.filter(|v| !v.trim().is_empty()), host_token.filter(|v| !v.trim().is_empty()));
    let previous = core.config.lock().unwrap().clone();
    config.tracker.token_origin = providers::next_binding(&previous.tracker.token_origin, &config.tracker.kind, &config.tracker.url, tracker_token.is_some())
        .map_err(|e| format!("İş takip sistemi: {e}"))?;
    config.host.token_origin = providers::next_binding(&previous.host.token_origin, &config.host.kind, &config.host.url, host_token.is_some())
        .map_err(|e| format!("{}: {e}", config.host.kind.label()))?;
    if let Some(value) = tracker_token { providers::save_tracker_token(value.trim())?; core.has_tracker_token.store(true, Ordering::SeqCst); }
    if let Some(value) = host_token { providers::save_host_token(value.trim())?; core.has_host_token.store(true, Ordering::SeqCst); }
    save_json(&core.data_dir.join("config.json"), &config)?;
    *core.config.lock().unwrap() = config;
    // Adres, proje ya da token değişmiş olabilir: sağlayıcılar sonraki kullanımda güncel ayarla yeniden kurulur.
    core.providers.reset();
    // Token ya da proje değişmiş olabilir: job yeniden koşturma yetkisi yeniden denensin.
    core.host_job_retry_no_permission.store(false, Ordering::SeqCst);
    publish(&app, &core);
    Ok(snapshot(&core))
}

async fn fetch_issues(core: &Core, config: &Config) -> Result<Vec<Issue>, String> {
    Ok(core.tracker(config)?.assigned_open().await?.into_iter().map(Issue::from).collect())
}

fn eligible(issue: &Issue, config: &Config) -> bool {
    issue.project == config.tracker.project &&
    config.tracker.eligible_types.iter().any(|t| t.eq_ignore_ascii_case(&issue.kind)) &&
    !config.tracker.states.closed.iter().any(|s| s == &issue.state)
}

/// Bitmiş işin worktree'si (MR birleşmeden kapanınca) temizlendiyse iş kendiliğinden yeniden açılmaz: WatchCi ve
/// SyncBase worktree'siz düşer. MR GitLab'de yeniden açıldıysa kullanıcıya bir kez günlükle söylenir.
fn reopen_blocked_by_cleanup(core: &Core, job_id: &str) -> bool {
    let Some(job) = job_copy(core, job_id) else { return true };
    if !job.worktree.is_empty() && Path::new(&job.worktree).exists() { return false; }
    if core.done_attempted.lock().unwrap().insert(format!("{}#worktree", job_id)) {
        with_job(core, job_id, |j| j.logs.push("MR yeniden açık ve düzeltme istiyor ama worktree temizlenmişti; Slipway işi kendiliğinden açmıyor, elle bakın.".into()));
    }
    true
}

/// Pipeline izleyicisi olmayan (eski akış / bitmiş) MR'ların CI durumunu tazeler.
async fn refresh_ci(app: &AppHandle, core: &Arc<Core>, config: &Config) {
    let Ok(gl) = core.host(config) else { return };
    let candidates: Vec<(String, u64)> = core.jobs.lock().unwrap().iter()
        .filter(|job| job.status != "watching_ci" && job.status != "closed")
        .filter_map(|job| job.mr_iid.map(|iid| (job.id.clone(), iid))).collect();
    let mut reopen: Vec<(String, String)> = Vec::new();
    let mut conflicted: Vec<String> = Vec::new();
    // MR'ı birleşmiş ya da kapanmış, bitmiş işler: kalıntıları temizlenir (karar `rules::cleanup_plan`'da).
    let mut finished: Vec<String> = Vec::new();
    for (job_id, iid) in candidates {
        if let Ok(value) = gl.change(iid).await {
            let ci = value.head_status.as_ref().map(|s| s.label().to_owned());
            let sha = value.head_check_sha.clone();
            let open = value.state == CrState::Open;
            let job = job_copy(core, &job_id);
            with_job(core, &job_id, |job| job.ci_status = ci.clone());
            if matches!(value.state, CrState::Merged | CrState::Closed) {
                if let Some(j) = job.as_ref().filter(|j| j.status == "done" || rules::closes_on_merge(&j.status)) {
                    if !j.worktree.is_empty() && Path::new(&j.worktree).exists() { finished.push(j.issue_id.clone()); }
                }
            }
            // MR birleştiyse onay ya da müdahale bekleyen iş kapanır (MR elle birleştirilince iş onayda kalıyordu).
            // Bir adım sürerken MR birleştiyse (aksi hâlde Slipway eşitleme kontrollerini koşmaya devam ediyordu)
            // adım durdurulur; durmuş iş sonraki turda aşağıdaki yoldan kapanır.
            if value.state == CrState::Merged && job.as_ref().is_some_and(|j| j.status != "stopping" && !rules::closes_on_merge(&j.status) && j.status != "done") {
                if let Some(cancel) = core.cancels.lock().unwrap().get(&job_id) {
                    cancel.store(true, Ordering::SeqCst);
                    with_job(core, &job_id, |j| j.logs.push(format!("{} birleşti; süren adım durduruluyor.", gl.kind().change_label(iid))));
                }
            }
            if value.state == CrState::Merged && job.as_ref().is_some_and(|j| rules::closes_on_merge(&j.status)) {
                let busy = core.active.lock().unwrap().contains(&job_id) || core.cancels.lock().unwrap().contains_key(&job_id);
                if !busy {
                    let leftover = match job.as_ref().map(|j| PathBuf::from(&j.worktree)) {
                        Some(path) if path.exists() => {
                            let _ = git(&path, &["fetch", "--quiet", "origin", &config.workspace.base_branch]).await;
                            git(&path, &["diff", "--stat", &format!("origin/{}", config.workspace.base_branch), "HEAD"]).await.unwrap_or_default().trim().to_string()
                        }
                        _ => String::new(),
                    };
                    // Kullanım sınırı ve taban kırık beklemesi ölçüm satırı yazmaz; birleşmeyle kapanan bu işin metrics.jsonl'da
                    // son satırı olsun.
                    let was_waiting = job.as_ref().is_some_and(|j| j.status == WAITING_LIMIT || j.status == BASE_BROKEN);
                    with_job(core, &job_id, |j| {
                        j.status = "done".into(); j.stop_reason = None;
                        j.message = format!("{} birleşti; iş kapatıldı.", gl.kind().change_label(iid));
                        j.logs.push(format!("{} birleşti; onay/müdahale bekleyen iş kapatıldı.", gl.kind().change_label(iid)));
                        if !leftover.is_empty() { j.logs.push(format!("Uyarı: dalda master'a girmemiş değişiklik kaldı:\n{}", leftover)); }
                    });
                    if was_waiting { write_metrics(core, &job_id, "done"); }
                    continue;
                }
            }
            // Taban beklerken MR birleşmeden kapatıldıysa bekleme biter; yoksa taban düzelince boşuna eşitleyip push'lardı.
            if value.state == CrState::Closed && job.as_ref().is_some_and(|j| rules::stops_on_mr_close(&j.status)) {
                let busy = core.active.lock().unwrap().contains(&job_id) || core.cancels.lock().unwrap().contains_key(&job_id);
                if !busy {
                    with_job(core, &job_id, |j| {
                        j.status = "stopped".into(); j.stop_reason = Some("stopped".into()); j.base_broken = None;
                        j.message = format!("{} kapatıldı; taban beklemesi bırakıldı.", gl.kind().change_label(iid));
                        j.logs.push(format!("{} birleşmeden kapatıldı; taban beklemesi bırakıldı.", gl.kind().change_label(iid)));
                    });
                    write_metrics(core, &job_id, "stopped");
                    continue;
                }
            }
            // Tamamlanmış işin açık MR'ı pipeline yeşilken taban dalla çakıştıysa iş taban eşitlemesinden açılır.
            if rules::change_conflicts(&value) && job.as_ref().is_some_and(|j| j.status == "done") {
                let busy = core.active.lock().unwrap().contains(&job_id) || core.cancels.lock().unwrap().contains_key(&job_id);
                if !busy && !reopen_blocked_by_cleanup(core, &job_id) { conflicted.push(job_id.clone()); continue; }
            }
            // Tamamlanmış işin açık MR'ında pipeline sonradan kırıldıysa (yeni push, master birleştirmesi) iş kendiliğinden açılır.
            if open && value.head_status == Some(CiStatus::Failed) && !sha.is_empty() {
                if let Some(job) = job.filter(|j| j.status == "done" && j.pipeline.as_ref().map(|p| p.sha != sha || p.status != "failed").unwrap_or(true)) {
                    let busy = core.active.lock().unwrap().contains(&job_id) || core.cancels.lock().unwrap().contains_key(&job_id);
                    if !busy && config.flow.max_ci_rounds > job.ci_round && !reopen_blocked_by_cleanup(core, &job_id) { reopen.push((job_id.clone(), job.worktree.clone())); }
                }
            }
        }
    }
    for (job_id, worktree) in reopen {
        let job = match job_copy(core, &job_id) { Some(j) => j, None => continue };
        let path = PathBuf::from(&worktree);
        // Uzak dalda başkasının commit'i varsa (ör. master birleştirmesi) worktree temizse ileri sar.
        if path.exists() && git(&path, &["status", "--porcelain"]).await.map(|s| s.trim().is_empty()).unwrap_or(false) {
            if fetch_branch(&path, &job.branch).await.unwrap_or(false) {
                let _ = git(&path, &["merge", "--ff-only", &format!("origin/{}", job.branch)]).await;
            }
        }
        with_job(core, &job_id, |j| { j.status = "queued".into(); j.message = "MR pipeline'ı kırıldı; Slipway düzeltmeye başlıyor".into(); j.stop_reason = None;
            j.logs.push("Tamamlanmış işin MR pipeline'ı kırıldı; iş kendiliğinden yeniden açıldı.".into()); });
        tauri::async_runtime::spawn(run_queued(app.clone(), core.clone(), job_id, Phase::WatchCi));
    }
    for job_id in conflicted {
        with_job(core, &job_id, |j| { reset_rounds_for_conflict(j); j.status = "queued".into();
            j.message = "MR taban dalla çakışıyor; Slipway eşitlemeye başlıyor".into(); j.stop_reason = None;
            j.logs.push("Tamamlanmış işin MR'ı taban dalla çakışıyor; iş kendiliğinden yeniden açıldı.".into()); });
        tauri::async_runtime::spawn(run_queued(app.clone(), core.clone(), job_id, Phase::SyncBase));
    }
    if config.flow.cleanup_enabled {
        let fresh: Vec<String> = { let mut tried = core.cleanup_tried.lock().unwrap(); finished.into_iter().filter(|id| tried.insert(id.clone())).collect() };
        if !fresh.is_empty() { spawn_cleanup(app, core, fresh); }
    }
    publish(app, core);
}

/// Taban kırık bekleyen (`base_broken`) işlerden, taban dalın daha yeni bitmiş pipeline'ında beklenen job'ları yeşile
/// dönenleri tabanı eşitlemek üzere sürdürür (SyncBase). Taban günlerce kırık kalabilir; bekleme açılışta da sürer.
async fn resume_base_recovered(app: &AppHandle, core: &Arc<Core>, config: &Config) {
    let waiting: Vec<(String, String, BaseBroken)> = core.jobs.lock().unwrap().iter()
        .filter(|j| j.status == BASE_BROKEN)
        .filter_map(|j| j.base_broken.clone().map(|b| (j.id.clone(), j.base_branch.clone(), b))).collect();
    if waiting.is_empty() { return; }
    let Ok(gl) = core.host(config) else { return };
    let mut latest: HashMap<String, Option<(u64, Vec<CheckJob>)>> = HashMap::new();
    for (job_id, branch, broken) in waiting {
        if !latest.contains_key(&branch) {
            let found = match gl.branch_checks(&branch).await.ok().and_then(|list| rules::latest_finished_check(&list)) {
                Some(p) => gl.check_jobs(p.id).await.ok().map(|jobs| (p.id, jobs)),
                None => None,
            };
            latest.insert(branch.clone(), found);
        }
        let Some((pipeline_id, jobs)) = latest.get(&branch).cloned().flatten() else { continue };
        if !rules::base_checks_recovered(&broken.jobs, broken.base_pipeline, pipeline_id, &jobs) { continue; }
        if core.active.lock().unwrap().contains(&job_id) || core.cancels.lock().unwrap().contains_key(&job_id) { continue; }
        with_job(core, &job_id, |j| j.logs.push(format!("Taban dal {} pipeline #{}'de {} yeşile döndü; dal eşitlenip iş sürüyor.", branch, pipeline_id, broken.jobs.join(", "))));
        if let Err(error) = retry_job_with(app, core, &job_id, None, true) {
            // Eşzamanlı başka eşitleme işi zaten sürdürdüyse (durum artık base_broken değil) günlüğe yazılmaz.
            if job_copy(core, &job_id).is_some_and(|j| j.status == BASE_BROKEN) {
                with_job(core, &job_id, |j| j.logs.push(format!("Taban beklemesinden sürdürülemedi: {}", error)));
            }
        }
    }
    publish(app, core);
}

/// Çakışma turu yeni bir döngüdür: düzeltme/inceleme sayaçları sıfırlanır (eski tur sayısı hakkı yemesin) ve onay
/// kapısı yeniden kurulur; push öncesi kullanıcı çözümü görür.
fn reset_rounds_for_conflict(job: &mut Job) {
    job.fix_round = 0;
    job.review_round = 0;
    job.acknowledged.retain(|a| a != stop_reason::MR_APPROVAL);
    job.metrics.conflict_reopens += 1;
}

async fn sync_internal(app: &AppHandle, core: Arc<Core>) -> Result<Dashboard, String> {
    let config = core.config.lock().unwrap().clone();
    if !ready(&config, &core) { return Err(not_ready_error(&core, "Önce bağlantı ve proje ayarlarını tamamlayın.")); }
    let mut issues = fetch_issues(&core, &config).await?;
    // GitLab'daki MR bağlantıları (Slipway dışı açılanlar dahil); hata olursa liste bağlantısız kalır.
    let mut mr_links_ok = false;
    if let Ok(host) = core.host(&config) {
        if let Ok(links) = host.change_links_by_issue().await {
            mr_links_ok = true;
            for issue in issues.iter_mut() {
                if let Some(link) = links.get(&issue.id) {
                    issue.mr_url = Some(link.url.clone()); issue.mr_state = Some(link.state.label().to_owned()); issue.mr_iid = Some(link.number);
                    issue.mr_pipeline = link.check_status.as_ref().map(|s| s.label().to_owned()); issue.mr_merge_status = link.merge_detail.clone(); issue.mr_primary = link.primary;
                }
            }
        }
    }
    mark_merged_done(app, &core, &config, &mut issues).await;
    let ids: HashSet<String> = issues.iter().map(|issue| issue.id.clone()).collect();
    let initialized = core.initialized.swap(true, Ordering::SeqCst);
    // `auto_start`: uygun iş (açık, kabul ölçütü yazılı, açık bağımlılığı yok) akışta iş yokken kendiliğinden başlar;
    // aynı anda en çok bir iş. Başlamayan işin nedeni listede görünür. İlk eşitlemede ve MR bilgisi okunamayan
    // eşitlemede başlatılmaz (açık MR'ı olan iş uygun görünürdü).
    let pick = if config.flow.auto_start {
        let (with_job, in_flow) = {
            let jobs = core.jobs.lock().unwrap();
            (jobs.iter().map(|j| j.issue_id.clone()).collect::<HashSet<_>>(), jobs.iter().filter(|j| rules::counts_in_flow(&j.status)).count())
        };
        for issue in issues.iter_mut() {
            issue.auto_start_block = rules::auto_start_block_profile(config.profile(), issue, &config.tracker.project, &config.tracker.eligible_types, &config.tracker.states.start, &config.tracker.states.closed, with_job.contains(&issue.id), rules::is_keep_open(&issue.id, &config.tracker.keep_open_issues));
        }
        let candidates: Vec<(String, Option<String>)> = issues.iter().map(|i| (i.id.clone(), i.auto_start_block.clone())).collect();
        rules::auto_start_pick(&candidates, in_flow, initialized, mr_links_ok).and_then(|id| issues.iter().find(|i| i.id == id).cloned())
    } else { None };
    *core.issues.lock().unwrap() = issues;
    core.issues_synced.store(true, Ordering::SeqCst);
    core.known_ids.lock().unwrap().extend(ids);
    publish(app, &core);
    refresh_ci(app, &core, &config).await;
    resume_base_recovered(app, &core, &config).await;
    if let Some(issue) = pick {
        let id = issue.id.clone();
        match enqueue(app.clone(), core.clone(), issue, config.workspace.base_branch.clone()) {
            Ok(()) => {
                let job_id = core.jobs.lock().unwrap().iter().find(|j| j.issue_id == id).map(|j| j.id.clone());
                if let Some(job_id) = job_id { append_log(app, &core, &job_id, "Otomatik başlatıldı: iş açık, kabul ölçütü yazılı, açık bağımlılığı yok ve akışta başka iş yoktu.".into()); }
            }
            Err(error) => eprintln!("auto_start {}: {}", id, error),
        }
    }
    Ok(snapshot(&core))
}

/// MR'ı birleşmiş işleri YouTrack'te kapanış durumuna alır. Başarılı kapanış her eşitlemede yeniden değerlendirilir:
/// birleşmeden sonra koşan MR pipeline'ının `youtrack-in-review` işi Done'ı In Review'a geri çekebiliyor,
/// master pipeline'ının `youtrack-testing` işi de Testing'e. Yalnız başarısız deneme oturumda bir kez yapılır.
/// `keep_open_issues` işleri kapatılmaz: birleşen MR başına bir kez `youtrack_reopen_state`'e alınır (parçalı
/// teslim). CI geri çekerse birleşmeden sonraki 90 dakikada MR başına en çok 3 kez yeniden yazılır; sayaç
/// state.json'daki `reopened_mrs`'te (`rules::merged_action`).
async fn mark_merged_done(app: &AppHandle, core: &Core, config: &Config, issues: &mut [Issue]) {
    for issue in issues.iter_mut() {
        // Elle kapatılan iş (`closed`) Slipway'de sürmüyor, ama Slipway bitirmedi: yalnız In Review/Testing'den kapanır.
        let job_id = core.jobs.lock().unwrap().iter().find(|job| job.issue_id == issue.id).map(|job| (job.id.clone(), job.status.clone()));
        let running = job_id.as_ref().is_some_and(|(_, status)| status != "done" && status != "closed");
        let finished = job_id.as_ref().is_some_and(|(_, status)| status == "done");
        let keep_open = rules::is_keep_open(&issue.id, &config.tracker.keep_open_issues);
        let key = rules::reopen_key(&issue.id, issue.mr_iid.unwrap_or_default());
        let (count, seen_secs) = if keep_open && issue.mr_state.as_deref() == Some("merged") {
            let count = core.reopened_mrs.lock().unwrap().get(&key).copied().unwrap_or(0);
            let seen = *core.merged_seen.lock().unwrap().entry(key.clone()).or_insert_with(std::time::Instant::now);
            (count, seen.elapsed().as_secs())
        } else { (0, 0) };
        let action = rules::merged_action(issue, &config.tracker.project, &config.tracker.states.done, &config.tracker.states.reopen,
            keep_open, count, running, finished, seen_secs);
        let attempt_key = if keep_open { format!("{}#reopen{}", key, count) } else { issue.id.clone() };
        let state = match action {
            rules::MergedAction::None => continue,
            rules::MergedAction::Record => {
                core.reopened_mrs.lock().unwrap().insert(key, 1);
                if let Err(error) = persist(core) { eprintln!("{}: yeniden açılış kaydı state.json'a yazılamadı: {}", issue.id, error); }
                continue;
            }
            rules::MergedAction::Done => config.tracker.states.done.trim(),
            rules::MergedAction::Reopen => config.tracker.states.reopen.trim(),
        };
        if core.done_attempted.lock().unwrap().contains(&attempt_key) { continue; }
        let result = tracker_set_state(core, config, &issue.id, state).await;
        let line = match (&result, keep_open) {
            (Ok(()), false) => format!("{} birleşti; YouTrack durumu {} → {}.", config.host.kind.change_label(issue.mr_iid.unwrap_or_default()), issue.state, state),
            (Ok(()), true) if count > 0 => format!("{} birleşmişti, CI işi {} durumuna geri çekti; açık tutulan iş yeniden {} yapıldı ({}/{}).", config.host.kind.change_label(issue.mr_iid.unwrap_or_default()), issue.state, state, count + 1, rules::KEEP_OPEN_MAX_REOPENS),
            (Ok(()), true) => format!("{} birleşti; iş parça parça teslim ediliyor (keep_open_issues), YouTrack durumu {} → {}. Sonraki parça elle başlatılır.", config.host.kind.change_label(issue.mr_iid.unwrap_or_default()), issue.state, state),
            (Err(error), _) => format!("MR birleşti ama YouTrack durumu {} yapılamadı: {}", state, error),
        };
        match &job_id { Some((id, _)) => append_log(app, core, id, line), None => eprintln!("{}: {}", issue.id, line) }
        match result {
            Ok(()) => {
                issue.state = state.to_string();
                if keep_open {
                    core.reopened_mrs.lock().unwrap().insert(key, count + 1);
                    if let Err(error) = persist(core) { eprintln!("{}: yeniden açılış kaydı state.json'a yazılamadı: {}", issue.id, error); }
                }
            }
            Err(_) => { core.done_attempted.lock().unwrap().insert(attempt_key); }
        }
    }
}

#[tauri::command]
async fn sync_now(app: AppHandle, core: State<'_, Arc<Core>>) -> Result<Dashboard, String> {
    sync_internal(&app, core.inner().clone()).await
}

#[tauri::command]
async fn check_connections(core: State<'_, Arc<Core>>) -> Result<Vec<CheckRow>, String> {
    let config = core.config.lock().unwrap().clone();
    let mut checks = Vec::new();
    let mut profile_config = config.clone();
    checks.push(match profile_config.load_profile() {
        Ok(()) => CheckResult { name: "Proje profili".into(), ok: true, detail: profile_config.profile().name.clone() },
        Err(error) => CheckResult { name: "Proje profili".into(), ok: false, detail: error },
    });
    if let Ok(tracker) = core.tracker(&config) {
        checks.extend(tracker.probe().await);
    } else { checks.push(CheckResult { name: "YouTrack API".into(), ok: false, detail: "Token yok".into() }); }
    let (host_label, change_abbr) = (config.host.kind.label(), config.host.kind.change_abbr());
    if let Ok(gl) = core.host(&config) {
        checks.extend(setup::host_checks(gl.as_ref(), &config).await);
    } else { checks.push(CheckResult { name: format!("{} {} okuma", host_label, change_abbr), ok: false, detail: "Token yok".into() }); }
    if !config.workspace.repo_path.is_empty() {
        let repo = Path::new(&config.workspace.repo_path);
        checks.push(match git(repo, &["ls-remote", "--symref", "origin", "HEAD"]).await {
            Ok(_) => CheckResult { name: "Git remote".into(), ok: true, detail: "Depoya erişim var".into() },
            Err(error) => CheckResult { name: "Git remote".into(), ok: false, detail: error },
        });
    } else { checks.push(CheckResult { name: "Git remote".into(), ok: false, detail: "Yerel depo seçilmedi".into() }); }
    let selected = agent::backend(&config)?;
    let cli_checks = agent::cli_checks(&config, selected).await;
    if !cli_checks.is_empty() { checks.extend(cli_checks); } else {
    let is_codex = selected == agent::Backend::Codex;
    let executable = if is_codex { codex::codex_executable(&config.agent.backends.codex.path) } else { claude::claude_executable(&config.agent.backends.claude.path) };
    let cli_name = if is_codex { "Codex" } else { "Claude Code" };
    checks.push(match timeout(Duration::from_secs(10), Command::new(&executable).arg("--version").output()).await {
        Ok(Ok(output)) if output.status.success() => CheckResult { name: cli_name.into(), ok: true, detail: String::from_utf8_lossy(&output.stdout).trim().to_string() },
        _ => CheckResult { name: cli_name.into(), ok: false, detail: format!("Komut çalıştırılamadı: {}", executable.display()) },
    });
    }
    checks.push(match detect_node_bin(&config.workspace.node_bin_dir) {
        Some(bin) => match timeout(Duration::from_secs(10), Command::new(bin.join(platform::exe("node"))).arg("--version").output()).await {
            Ok(Ok(output)) if output.status.success() => {
                let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
                CheckResult { name: "Node 20".into(), ok: version.starts_with("v20."), detail: format!("{} ({})", version, bin.display()) }
            }
            _ => CheckResult { name: "Node 20".into(), ok: false, detail: "node çalıştırılamadı".into() },
        },
        None => CheckResult { name: "Node 20".into(), ok: false, detail: "nvm v20.* bulunamadı; Ayarlar'da Node klasörü verin".into() },
    });
    // Görsel doğrulama profilde (checks.visual) açıksa hesap denetlenir; generic profilde kapalı.
    if config.profile().checks.as_ref().is_some_and(|c| c.visual.is_some()) {
        let visual_ok = claude::visual_env_path(&config).map(|p| fs::read_to_string(p).map(|t| t.contains("A11Y_USER=") && t.contains("A11Y_PASSWORD=")).unwrap_or(false)).unwrap_or(false);
        checks.push(CheckResult { name: "Görsel doğrulama hesabı".into(), ok: visual_ok,
            detail: if visual_ok { "A11Y_USER/A11Y_PASSWORD tanımlı".into() } else { format!("{} içinde A11Y_USER ve A11Y_PASSWORD gerekli (görsel doğrulama test hesabı)", claude::visual_env_path(&config).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "visual.env".into())) } });
    }
    if config.check_script_path().trim().is_empty() {
        checks.push(CheckResult { name: "Kontrol betiği".into(), ok: !config.workspace.test_command.trim().is_empty(), detail: "Betik yok; yedek test komutu kullanılacak".into() });
    } else {
        let script = config.check_script_path();
        let path = Path::new(script.trim());
        let pytest = Path::new(&checks_dir(&config)).join("pytest.sh");
        checks.push(CheckResult { name: "Kontrol betiği".into(), ok: path.is_file(),
            detail: format!("{}{}", path.display(), if pytest.exists() { " · pytest.sh var" } else { " · pytest.sh yok (Claude backend testi koşamaz)" }) });
    }
    Ok(check_rows(checks))
}

/// Abonelik kullanımı backend adıyla birlikte 2 dakika önbellekte tutulur.
static USAGE_CACHE: std::sync::OnceLock<Mutex<Option<(String, std::time::Instant, ClaudeUsage)>>> = std::sync::OnceLock::new();

/// Bu sistemde hangi platform özellikleri var (uyku engeli, Colima ile Docker başlatma, bash). Arayüz desteklenmeyen
/// özelliği "bu platformda desteklenmiyor" diye gösterir.
#[tauri::command]
fn platform_capabilities(core: State<'_, Arc<Core>>) -> platform::PlatformCapabilities {
    let config = core.config.lock().unwrap().clone();
    let path = claude::job_env(&config, "").into_iter().find(|(k, _)| k == "PATH").map(|(_, v)| v).unwrap_or_default();
    platform::capabilities(&path)
}

#[tauri::command]
async fn claude_usage(core: State<'_, Arc<Core>>) -> Result<ClaudeUsage, String> {
    let config = core.config.lock().unwrap().clone();
    let cache = USAGE_CACHE.get_or_init(|| Mutex::new(None));
    if let Some((backend, at, usage)) = cache.lock().unwrap().as_ref() {
        if backend == &config.agent.backend && at.elapsed() < Duration::from_secs(120) { return Ok(usage.clone()); }
    }
    let usage = agent::usage(&core.client, &config).await;
    *cache.lock().unwrap() = Some((config.agent.backend, std::time::Instant::now(), usage.clone()));
    Ok(usage)
}

#[tauri::command]
fn start_issue(app: AppHandle, core: State<'_, Arc<Core>>, issue_id: String, base_branch: String) -> Result<Dashboard, String> {
    let config = core.config.lock().unwrap().clone();
    if !ready(&config, &core) { return Err(not_ready_error(&core, "Önce ayarları ve tokenları tamamlayın.")); }
    let issue = core.issues.lock().unwrap().iter().find(|issue| issue.id == issue_id).cloned().ok_or("İş bulunamadı; önce yenileyin.")?;
    if !eligible(&issue, &config) { return Err("Bu iş otomatik kod akışı için uygun değil.".into()); }
    if !valid_ref(&base_branch) { return Err("Geçersiz hedef branch adı.".into()); }
    enqueue(app, core.inner().clone(), issue, base_branch)?;
    Ok(snapshot(&core))
}

#[tauri::command]
fn retry_job(app: AppHandle, core: State<'_, Arc<Core>>, job_id: String, acknowledge: Option<Vec<String>>) -> Result<Dashboard, String> {
    retry_job_inner(&app, core.inner(), &job_id, acknowledge)?;
    Ok(snapshot(&core))
}

const BOOT_BUSY: &str = "Açılış temizliği sürüyor (artık süreçler ve test yığınları); birkaç saniye sonra yeniden deneyin.";

fn retry_job_inner(app: &AppHandle, core: &Arc<Core>, job_id: &str, acknowledge: Option<Vec<String>>) -> Result<(), String> {
    retry_job_with(app, core, job_id, acknowledge, false)
}

/// `automatic`: Slipway'in kendi başlattığı yeniden deneme (kullanım sınırı beklemesinin bitişi); müdahale sayılmaz.
fn retry_job_with(app: &AppHandle, core: &Arc<Core>, job_id: &str, acknowledge: Option<Vec<String>>, automatic: bool) -> Result<(), String> {
    let job = job_copy(core, job_id).ok_or("Çalışma bulunamadı.")?;
    if !matches!(job.status.as_str(), "needs_attention" | "stopped" | "awaiting_approval" | WAITING_LIMIT | BASE_BROKEN) {
        return Err("Yalnızca durmuş, onay ya da müdahale bekleyen iş yeniden başlatılabilir.".into());
    }
    if rules::boot_blocks_resume(core.boot_done.load(Ordering::SeqCst), job.stop_reason.as_deref()) { return Err(BOOT_BUSY.into()); }
    if core.active.lock().unwrap().contains(job_id) || core.cancels.lock().unwrap().contains_key(job_id) {
        return Err("Bu çalışma hâlâ sürüyor.".into());
    }
    let resumed = job.resume_phase.as_deref().and_then(Phase::parse).unwrap_or_else(|| resume_phase_for_status(&job.status));
    let acks = acknowledge.clone().unwrap_or_default();
    let acking = |reason: &str| job.stop_reason.as_deref() == Some(reason) && acks.iter().any(|a| a == reason);
    // Bölme önerisine "tek parça devam": tam kodlama istemi büyük iş kapısı olmadan verilir.
    if acking(stop_reason::SPLIT_PROPOSED) { core.pending_fix.lock().unwrap().insert(job_id.to_string(), FixKind::Unsplit); }
    // Eksik çizelge/kanıt kabul edildi: rapor bitmiş sayılır, Claude'a dönülmeden kontrollerden sürer.
    let accept_incomplete = acking(stop_reason::INCOMPLETE);
    let pending = core.pending_fix.lock().unwrap().contains_key(job_id);
    // Engel bildiren rapor (blocked) bitmiş iş sayılmaz: yeniden denemede kontrollere değil Claude'a dönülür.
    let finished_report = job.report.as_ref().is_some_and(|r| r.status == "done");
    let start = rules::retry_start(resumed, pending, finished_report, if accept_incomplete { None } else { job.stop_reason.as_deref() });
    let (reset_fix, reset_review, reset_ci) = rules::rounds_reset_on_retry(job.stop_reason.as_deref());
    let message = job.message.clone();
    let approving = job.status == "awaiting_approval" && acknowledge.as_ref().map(|a| a.iter().any(|r| r == stop_reason::MR_APPROVAL)).unwrap_or(false);
    // Sınır beklemesinden kendiliğinden dönüş müdahale değildir; yeniden deneme sayılmaz. Kullanıcı "Beklemeden şimdi
    // dene" derse sayılır.
    let after_limit = automatic && (job.status == WAITING_LIMIT || job.status == BASE_BROKEN);
    let base_note_removed = job.base_broken.is_some() && job.report.is_some();
    let rerun_sha = job.pipeline.as_ref().map(|p| p.sha.clone());
    let infra_only = core.config.lock().unwrap().flow.ci_retry_infra_only;
    with_job(core, job_id, |job| {
        // CI izlemesinde altyapı yüzünden duran işi kullanıcı açıkça yeniden denediyse o commit bir yeniden koşu hakkı daha alır.
        if rules::grant_ci_rerun_on_retry(&mut job.ci_retried_shas, rerun_sha.as_deref(), job.stop_reason.as_deref(),
            job.resume_phase.as_deref(), infra_only, automatic) {
            job.logs.push("Kullanıcı yeniden denedi; bu commit için bir altyapı yeniden koşu hakkı daha verildi.".into());
        }
        close_approval_wait(&mut job.metrics, Utc::now());
        if approving { job.metrics.approvals += 1; } else if !after_limit { job.metrics.retries += 1; }
        job.retry_at = None;
        // Taban beklemesi biter: notu MR açıklamasından çıkar (taban hâlâ kırıksa izleme yeniden ekler).
        if let Some(broken) = job.base_broken.take() {
            if let Some(r) = job.report.as_mut() { r.mr.notes = r.mr.notes.replace(&format!("\n- {}", broken.note), "").replace(&broken.note, ""); }
        }
        if accept_incomplete {
            let note = format!("Kullanıcı onayıyla kabul edilen eksik çizelge/test kanıtı: {}", rules::incomplete_gaps(&job.message));
            if let Some(r) = job.report.as_mut() { if !r.mr.notes.contains(&note) { r.mr.notes.push_str(&format!("\n- {}", note)); } }
        }
        for reason in acknowledge.unwrap_or_default() { if !job.acknowledged.contains(&reason) { job.acknowledged.push(reason); } }
        if start != resumed {
            job.logs.push(format!("Kaldığı yer {} idi; eski kontrol sonucuyla düzeltme açılmasın diye önce yerel kontroller güncel ağaçta koşacak.", resumed.as_str()));
        }
        if reset_fix || reset_review || reset_ci {
            job.logs.push(format!("Yeniden denemede tükenen tur sayacı sıfırlandı (düzeltme {}, inceleme {}, CI {}).",
                if reset_fix { "0" } else { "aynı" }, if reset_review { "0" } else { "aynı" }, if reset_ci { "0" } else { "aynı" }));
            if reset_fix { job.fix_round = 0; job.bench_fix_used = false; job.unverified_sent.clear(); }
            if reset_review { job.review_round = 0; }
            if reset_ci { job.ci_round = 0; }
        }
        // Devam yeni okuma dizisidir: önceki dizinin hataları ilk tek hatada işi durdurmasın.
        clear_ci_read_failures(job);
        job.stop_reason = None;
        job.status = "queued".into();
        job.message = format!("Yeniden sıraya alındı ({})", start.as_str());
    });
    if start == Phase::Code && !core.pending_fix.lock().unwrap().contains_key(job_id) {
        core.pending_fix.lock().unwrap().insert(job_id.to_string(), FixKind::Resume(message));
    }
    // Slot sırası çağrı sırasıyla: `--retry A --retry B` A'yı önce başlatır (görevler eşzamanlı doğunca sıra
    // rastgele olurdu). İptal izi şimdiden konur ki `acquire_slot` kaydı budamasın; bağımlılık bekleyen iş sıraya konmaz,
    // yoksa birleşme beklerken öndeki yeri herkesi tıkar.
    if rules::phase_needs_slot(start) && job.wait_for.is_empty() {
        core.cancels.lock().unwrap().insert(job_id.to_string(), Arc::new(AtomicBool::new(false)));
        let mut queue = core.slot_queue.lock().unwrap();
        if !queue.iter().any(|id| id == job_id) { queue.push_back(job_id.to_string()); }
    }
    publish(app, core);
    // Taban notu MR açıklamasından hemen çıkar: iş onay kapısında durur ya da durdurulursa push'a varmaz, not GitLab'da
    // kalırdı.
    if let (true, Some(iid)) = (base_note_removed, job.mr_iid) {
        let (app, core, id) = (app.clone(), core.clone(), job_id.to_string());
        tauri::async_runtime::spawn(async move {
            let config = core.config.lock().unwrap().clone();
            let Ok(gl) = core.host(&config) else { return };
            sync_mr_description(&app, &core, &id, &*gl, iid, &config).await;
        });
    }
    tauri::async_runtime::spawn(run_queued(app.clone(), core.clone(), job_id.to_string(), start));
    Ok(())
}

#[tauri::command]
fn rework_job(app: AppHandle, core: State<'_, Arc<Core>>, job_id: String, instructions: String) -> Result<Dashboard, String> {
    rework_job_inner(&app, core.inner(), &job_id, &instructions)?;
    Ok(snapshot(&core))
}

fn rework_job_inner(app: &AppHandle, core: &Arc<Core>, job_id: &str, instructions: &str) -> Result<(), String> {
    let job_id = job_id.to_string();
    let app = app.clone();
    let job = job_copy(core, &job_id).ok_or("Çalışma bulunamadı.")?;
    if !matches!(job.status.as_str(), "needs_attention" | "stopped" | "awaiting_approval" | "done") {
        return Err("Yalnızca bekleyen, durmuş ya da bitmiş iş geri gönderilebilir.".into());
    }
    if rules::boot_blocks_resume(core.boot_done.load(Ordering::SeqCst), job.stop_reason.as_deref()) { return Err(BOOT_BUSY.into()); }
    if core.active.lock().unwrap().contains(&job_id) || core.cancels.lock().unwrap().contains_key(&job_id) {
        return Err("Bu çalışma hâlâ sürüyor.".into());
    }
    let text = instructions.trim().to_string();
    if text.is_empty() { return Err("Talimat boş.".into()); }
    with_job(core, &job_id, |job| {
        close_approval_wait(&mut job.metrics, Utc::now());
        job.metrics.reworks += 1;
        // Kullanıcı talimatı yeni bir turdur: önceki düzeltme/inceleme turları hakkı yemesin.
        job.fix_round = 0;
        job.review_round = 0;
        job.stop_reason = None;
        job.acknowledged.retain(|a| a != stop_reason::MR_APPROVAL);
        job.status = "queued".into();
        job.message = "Kullanıcı talimatıyla Claude'a geri gönderildi".into();
        job.logs.push(format!("Kullanıcı talimatı: {}", text));
    });
    core.pending_fix.lock().unwrap().insert(job_id.clone(), FixKind::Rework(text));
    publish(&app, core);
    tauri::async_runtime::spawn(run_queued(app, core.clone(), job_id, Phase::Code));
    Ok(())
}

// ── Müdahale önerileri ve soru-cevap ──────────────────────────────────────

/// Öneri ve soru istemlerine giden iş durumu özeti.
fn advice_context_text(job: &Job, product: &str) -> String {
    let report = job.report.as_ref();
    let blocked = report.and_then(|r| r.blocked_reason.clone()).unwrap_or_default();
    let logs: Vec<String> = job.logs.iter().rev().take(40).rev().map(|l| tail_chars(l, 600)).collect();
    format!("Durum: {status} · durma sebebi: {reason}\nMesaj: {message}\nClaude'un engel gerekçesi: {blocked}\nWorktree: {wt} (dal {branch}, taban origin/{base})\nTurlar: düzeltme {fix}, inceleme {review}, CI {ci}\nYerel kontroller: {checks}\nBenchmark: {bench}\nMR: {mr}\nSon günlük satırları:\n{logs}",
        status = job.status, reason = job.stop_reason.clone().unwrap_or_default(), message = job.message,
        blocked = if blocked.is_empty() { "(yok)".into() } else { blocked }, wt = job.worktree, branch = job.branch, base = job.base_branch,
        fix = job.fix_round, review = job.review_round, ci = job.ci_round,
        checks = tail_chars(&prompts::checks_brief(job.checks.as_ref(), product), 2500),
        bench = job.bench.as_ref().map(|b| tail_chars(&bench_mr_lines(b), 2500)).unwrap_or_else(|| "(yok)".into()),
        mr = job.mr_url.clone().unwrap_or_else(|| "(yok)".into()), logs = tail_chars(&logs.join("\n"), 8000))
}

fn advice_options_text(advice: Option<&Advice>) -> String {
    advice.map(|a| a.options.iter().enumerate().map(|(i, o)| format!("{}. {} [{}{}]: {}{}", i + 1, o.label, o.action,
        if o.recommended { ", önerilen" } else { "" }, o.description, if o.instruction.is_empty() { String::new() } else { format!(" Talimat: {}", o.instruction) }))
        .collect::<Vec<_>>().join("\n")).unwrap_or_default()
}

/// `retry`: geçici hatada bekleyip yeniden dene (arka planda üretilen devam önerisi). Kullanıcının beklediği soru-cevapta
/// dakikalarca beklenmez.
async fn advice_claude(app: &AppHandle, core: &Core, job: &Job, label: &str, prompt: String, schema: &'static str, retry: bool, cancel: &AtomicBool) -> Result<Value, String> {
    let config = core.config.lock().unwrap().clone();
    let worktree = PathBuf::from(&job.worktree);
    if !worktree.exists() { return Err("Worktree yok.".into()); }
    let mut run = ClaudeRun { label: label.into(), issue_id: job.issue_id.clone(), prompt, session: SessionMode::New(Uuid::new_v4().to_string()),
        max_turns: 25, timeout: Duration::from_secs(600), tools: ToolProfile::ReadOnly, schema: Some(schema) };
    let mut outcome = run_agent((app, core, &job.id), &config, &worktree, &mut run, cancel, |_| {}).await;
    if retry {
        outcome = retry_transient(app, core, &job.id, &config, &worktree, &mut run, cancel, outcome, OnTransient::NewSession,
            |line| append_log(app, core, &job.id, line), |_| {}, |_| {}).await;
    }
    let outcome = outcome?;
    note_claude(core, &job.id, &outcome);
    outcome.structured.clone().or_else(|| serde_json::from_str(outcome.text.trim()).ok()).ok_or_else(|| "Claude yapılandırılmış cevap vermedi.".to_string())
}

/// İş müdahale bekliyorken Claude'dan devam seçenekleri ister (salt okuma oturumu).
async fn generate_advice(app: AppHandle, core: Arc<Core>, job_id: String) {
    let Some(job) = job_copy(&core, &job_id) else { return };
    if job.advice_pending { return; }
    with_job(&core, &job_id, |j| j.advice_pending = true);
    publish(&app, &core);
    let config = core.config.lock().unwrap().clone();
    let issue = issue_for_job(&core, &job, &config);
    // Geçici hata tekrarı ~21 dk sürebilir. Bu arada iş yeniden denenir ya da kapanırsa (durum/mesaj değişti) öneri
    // koşusu kesilir; geç gelen öneri ya da hata notu ilerlemiş işe yazılmaz.
    let cancel = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    { let (core, cancel, finished, job_id, status, message) = (core.clone(), cancel.clone(), finished.clone(), job_id.clone(), job.status.clone(), job.message.clone());
      tauri::async_runtime::spawn(async move {
          while !finished.load(Ordering::SeqCst) {
              if !job_copy(&core, &job_id).is_some_and(|j| j.status == status && j.message == message) { cancel.store(true, Ordering::SeqCst); break; }
              sleep(Duration::from_secs(2)).await;
          }
      }); }
    let result = advice_claude(&app, &core, &job, "advice", prompts::advice_profile(config.profile(), &issue, &advice_context_text(&job, &config.profile().product)), prompts::ADVICE_SCHEMA, true, &cancel).await;
    finished.store(true, Ordering::SeqCst);
    let moved_on = cancel.load(Ordering::SeqCst);
    let now = Utc::now().to_rfc3339();
    with_job(&core, &job_id, |j| {
        j.advice_pending = false;
        if moved_on { return; }
        match result.as_ref().ok().and_then(|v| normalize_advice(v, &job.message, &now)) {
            Some(advice) if j.message == job.message => j.advice = Some(advice),
            Some(_) => {}
            None => j.logs.push(format!("Claude devam önerisi üretemedi: {}", result.as_ref().err().cloned().unwrap_or_else(|| "geçerli seçenek yok".into()))),
        }
    });
    publish(&app, &core);
}

#[tauri::command]
fn advise_job(app: AppHandle, core: State<'_, Arc<Core>>, job_id: String) -> Result<Dashboard, String> {
    let job = job_copy(&core, &job_id).ok_or("Çalışma bulunamadı.")?;
    if ACTIVE_STATUSES.contains(&job.status.as_str()) { return Err("İş çalışırken öneri istenemez.".into()); }
    // Öneri oturumu kesilen işin worktree'sinde Slipway Claude'u açar; açılış temizliği onu artık süreç sanıp öldürmesin.
    if rules::boot_blocks_resume(core.boot_done.load(Ordering::SeqCst), job.stop_reason.as_deref()) { return Err(BOOT_BUSY.into()); }
    tauri::async_runtime::spawn(generate_advice(app, core.inner().clone(), job_id));
    Ok(snapshot(&core))
}

#[tauri::command]
async fn ask_job(app: AppHandle, core: State<'_, Arc<Core>>, job_id: String, question: String) -> Result<Dashboard, String> {
    let question = question.trim().to_string();
    if question.is_empty() { return Err("Soru boş.".into()); }
    let job = job_copy(&core, &job_id).ok_or("Çalışma bulunamadı.")?;
    if job.advice_pending { return Err("Claude önceki isteği hazırlıyor; biraz bekleyin.".into()); }
    if rules::boot_blocks_resume(core.boot_done.load(Ordering::SeqCst), job.stop_reason.as_deref()) { return Err(BOOT_BUSY.into()); }
    with_job(&core, &job_id, |j| j.advice_pending = true);
    publish(&app, &core);
    let config = core.config.lock().unwrap().clone();
    let issue = issue_for_job(&core, &job, &config);
    let chat = job.advice_chat.iter().map(|t| format!("S: {}\nC: {}", t.question, t.answer)).collect::<Vec<_>>().join("\n\n");
    let prompt = prompts::advice_answer(config.profile(), &issue, &advice_context_text(&job, &config.profile().product), &advice_options_text(job.advice.as_ref()), &tail_chars(&chat, 6000), &question);
    let result = advice_claude(&app, &core, &job, "advice-qa", prompt, prompts::ANSWER_SCHEMA, false, &AtomicBool::new(false)).await;
    let answer = match &result {
        Ok(v) => v["answer"].as_str().unwrap_or_default().trim().to_string(),
        Err(e) => format!("(cevap alınamadı: {})", e),
    };
    with_job(&core, &job_id, |j| { j.advice_pending = false; j.advice_chat.push(AdviceTurn { question: question.clone(), answer: answer.clone(), at: Utc::now().to_rfc3339() }); });
    publish(&app, &core);
    Ok(snapshot(&core))
}

/// Claude'un önerdiği seçenekle devam: talimatla geri gönder, kaldığı yerden sürdür ya da kapat.
#[tauri::command]
fn apply_advice(app: AppHandle, core: State<'_, Arc<Core>>, job_id: String, index: usize) -> Result<Dashboard, String> {
    let job = job_copy(&core, &job_id).ok_or("Çalışma bulunamadı.")?;
    let option = job.advice.as_ref().and_then(|a| a.options.get(index)).cloned().ok_or("Seçenek bulunamadı; önerileri yenileyin.")?;
    with_job(&core, &job_id, |j| { j.logs.push(format!("Kullanıcı Claude önerisini seçti: {} ({})", option.label, option.action)); j.advice = None; j.advice_chat.clear(); });
    match option.action.as_str() {
        "retry" => {
            let ack: Vec<String> = job.stop_reason.iter().filter(|r| r.as_str() != stop_reason::ERROR && r.as_str() != stop_reason::APP_RESTART).cloned().collect();
            retry_job_inner(&app, core.inner(), &job_id, Some(ack))?
        }
        "close" => close_job_inner(&app, core.inner(), &job_id)?,
        _ => rework_job_inner(&app, core.inner(), &job_id, &option.instruction)?,
    }
    Ok(snapshot(&core))
}

#[tauri::command]
fn close_job(app: AppHandle, core: State<'_, Arc<Core>>, job_id: String) -> Result<Dashboard, String> {
    close_job_inner(&app, core.inner(), &job_id)?;
    Ok(snapshot(&core))
}

/// İşi elle kapatır: Slipway o işe bir daha dokunmaz (yeniden açma, pipeline izleme, push yok). MR ve YouTrack'e yazılmaz.
/// MR sonradan birleşirse YouTrack kapanışı yalnız In Review/Testing'den. Kalıntı temizliği açıksa worktree, dal ve
/// yığınlar yalnız MR GitLab'de birleşmiş ya da kapalı okunursa kaldırılır (kirli ağaçta önce yama saklanır).
fn close_job_inner(app: &AppHandle, core: &Arc<Core>, job_id: &str) -> Result<(), String> {
    let job = job_copy(core, job_id).ok_or("Çalışma bulunamadı.")?;
    if !rules::can_close(&job.status) { return Err("Yalnızca durmuş, bekleyen ya da bitmiş iş kapatılabilir.".into()); }
    if core.active.lock().unwrap().contains(job_id) || core.cancels.lock().unwrap().contains_key(job_id) {
        return Err("Bu çalışma hâlâ sürüyor; önce durdurun.".into());
    }
    core.pending_fix.lock().unwrap().remove(job_id);
    let previous = job.status.clone();
    with_job(core, job_id, |j| {
        close_approval_wait(&mut j.metrics, Utc::now());
        j.status = "closed".into();
        j.stop_reason = None;
        j.message = "Elle kapatıldı; Slipway bu işe artık dokunmuyor.".into();
        j.logs.push(format!("İş elle kapatıldı (önceki durum: {}).", previous));
    });
    write_metrics(core, job_id, "closed");
    if core.config.lock().unwrap().flow.cleanup_enabled {
        core.cleanup_tried.lock().unwrap().insert(job.issue_id.clone());
        spawn_cleanup(app, core, vec![job.issue_id.clone()]);
    }
    publish(app, core);
    Ok(())
}

#[tauri::command]
fn stop_job(app: AppHandle, core: State<'_, Arc<Core>>, job_id: String) -> Result<(), String> {
    // Kullanım sınırı bekleyen işin koşan görevi yok; durdurmak kendiliğinden yeniden denemeyi kapatır.
    if job_copy(&core, &job_id).is_some_and(|j| j.status == WAITING_LIMIT) {
        with_job(&core, &job_id, |j| { j.retry_at = None; j.stop_reason = Some("stopped".into()); });
        update_job(&app, &core, &job_id, "stopped", "Kullanım sınırı beklemesi durduruldu");
        return Ok(());
    }
    // Taban kırık bekleyen işin de koşan görevi yok; durdurmak kendiliğinden sürdürmeyi kapatır.
    if job_copy(&core, &job_id).is_some_and(|j| j.status == BASE_BROKEN) {
        with_job(&core, &job_id, |j| j.stop_reason = Some("stopped".into()));
        update_job(&app, &core, &job_id, "stopped", "Taban dal beklemesi durduruldu");
        return Ok(());
    }
    let cancels = core.cancels.lock().unwrap();
    let cancel = cancels.get(&job_id).ok_or("Bu iş şu anda çalışmıyor.")?;
    cancel.store(true, Ordering::SeqCst);
    drop(cancels);
    update_job(&app, &core, &job_id, "stopping", "Durduruluyor");
    Ok(())
}

#[tauri::command]
fn get_check_log(core: State<'_, Arc<Core>>, job_id: String) -> Result<String, String> {
    let job = job_copy(&core, &job_id).ok_or("Çalışma bulunamadı.")?;
    let header = fs::read_to_string(&job.checks_log).ok().map(|t| strip_ansi(&t)).unwrap_or_default();
    match &job.checks {
        Some(summary) if !summary.steps.is_empty() => {
            let read = |path: &str| fs::read_to_string(path).ok().map(|t| strip_ansi(&t));
            Ok(rules::detailed_check_report(summary, &format!("{} · kontrol raporu\n{}", job.issue_id, header), read))
        }
        _ if !header.is_empty() => Ok(tail_chars(&header, 20_000)),
        _ => Err("Kontrol logu yok.".into()),
    }
}

// ── Kuyruk ────────────────────────────────────────────────────────────────

fn slug(text: &str) -> String {
    let mut result = String::new();
    let mut dash = false;
    for character in text.chars().flat_map(char::to_lowercase) {
        let mapped = match character { 'ç' => 'c', 'ğ' => 'g', 'ı' => 'i', 'ö' => 'o', 'ş' => 's', 'ü' => 'u', c => c };
        if mapped.is_ascii_alphanumeric() { result.push(mapped); dash = false; }
        else if !dash && !result.is_empty() { result.push('-'); dash = true; }
        if result.len() >= 50 { break; }
    }
    result.trim_matches('-').to_string()
}

fn enqueue(app: AppHandle, core: Arc<Core>, issue: Issue, base_branch: String) -> Result<(), String> {
    enqueue_after(app, core, issue, base_branch, Vec::new())
}

fn enqueue_after(app: AppHandle, core: Arc<Core>, issue: Issue, base_branch: String, wait_for: Vec<String>) -> Result<(), String> {
    if core.jobs.lock().unwrap().iter().any(|job| job.issue_id == issue.id) {
        return Err("Bu iş için zaten bir çalışma kaydı var.".into());
    }
    let prefix = core.config.lock().unwrap().profile().branch_prefix(&issue.kind).to_string();
    let branch = format!("{}/{}-{}", prefix, issue.id, slug(&issue.summary));
    let job = Job {
        id: Uuid::new_v4().to_string(), issue_id: issue.id.clone(), title: issue.summary.clone(),
        branch, base_branch, worktree: String::new(),
        status: "queued".into(), message: "Sırada".into(), logs: Vec::new(),
        mr_url: None, mr_iid: None, ci_status: None, session_id: Uuid::new_v4().to_string(),
        created_at: Utc::now().to_rfc3339(), updated_at: Utc::now().to_rfc3339(),
        fix_round: 0, review_round: 0, ci_round: 0, report: None, checks: None, pipeline: None,
        stop_reason: None, resume_phase: None, ci_fix_open: Some(false), ci_read_failures: 0, acknowledged: Vec::new(), approval_notes: Vec::new(), commits: Vec::new(),
        evidence: Vec::new(), review_session_ids: Vec::new(), diff_lines: 0, session_started: false, checks_log: String::new(), metrics: JobMetrics::default(), bench: None, bench_fix_used: false, unverified_sent: Vec::new(), unverified_tree: None, unverified_accepted: Vec::new(), criteria_grace_used: false, advice: None, advice_pending: false, advice_chat: Vec::new(), mr_description_sent: String::new(),
        ci_retried_shas: Vec::new(),
        checks_tree: None,
        reviewed_tree: None,
        wait_for,
        retry_at: None,
        review_complete: false,
        review_risks: Vec::new(),
        claude_notes: String::new(),
        review_unread: Vec::new(),
        base_broken: None,
        phase_started_at: Some(Utc::now().to_rfc3339()), phase_durations: Vec::new(),
        frozen_progress: None, progress: None,
    };
    let job_id = job.id.clone();
    core.jobs.lock().unwrap().push(job);
    publish(&app, &core);
    tauri::async_runtime::spawn(run_queued(app, core, job_id, Phase::Prepare));
    Ok(())
}

/// Komutun stdout'u; çıkış kodu ne olursa olsun, süre sınırı aşılırsa ya da başlamazsa boş. Süreç kill_on_drop ile ölür.
async fn stdout_within(mut command: Command, seconds: u64) -> String {
    command.stdin(Stdio::null()).kill_on_drop(true);
    match timeout(Duration::from_secs(seconds), command.output()).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).to_string(),
        _ => String::new(),
    }
}

/// Yarım kalan işin artıkları: worktree'de koşan Slipway süreçleri (Claude `--permission-mode dontAsk`, kontrol betikleri)
/// ve `<önek>-<iş>` / `<önek>-<iş>-claude` Docker yığınları. Kullanıcının kendi Claude oturumlarına dokunulmaz
/// (`rules::orphan_process_matches`). Açılışta arka planda koşar; her komutun süre sınırı var, Docker takılsa da biter
/// (eskiden setup içinde ana iş parçacığını bekletiyordu, pencere donardı).
/// Süreç listesi (`ps`) temizliğin başında BİR KEZ alınır: temizlik sürerken başlayan süreçler (kullanıcının açtığı iş,
/// sürdürülen kullanım sınırı işi) listede olmadığı için öldürülmez; Docker takılıp temizlik uzasa da pencere açılmaz.
async fn reap_orphans(config: &Config, interrupted: &[(String, String)]) {
    if interrupted.is_empty() { return; }
    // `ps`/`lsof`/`kill` Unix araçları; Windows'ta yetim süreç taraması yok (ajan ağacı kapanışta taskkill ile gider).
    if cfg!(windows) { return; }
    let mut killed = false;
    let ps = { let mut c = Command::new("ps"); c.args(["-axo", "pid=,command="]); stdout_within(c, 20).await };
    for line in ps.lines() {
        let line = line.trim();
        let Some((pid, command)) = line.split_once(' ') else { continue };
        if !rules::is_app_process(command) { continue; }
        let cwd = { let mut c = Command::new("lsof"); c.args(["-a", "-p", pid, "-d", "cwd", "-Fn"]); stdout_within(c, 10).await };
        if interrupted.iter().any(|(_, worktree)| rules::orphan_process_matches(command, &cwd, worktree)) {
            let mut kill = Command::new("kill"); kill.arg(pid).stdin(Stdio::null()).kill_on_drop(true);
            let _ = timeout(Duration::from_secs(5), kill.status()).await;
            killed = true;
        }
    }
    // Claude oturum kilidini bırakmadan sürdürme başlarsa "already in use" düşer; süreçlere kapanma payı.
    if killed { sleep(Duration::from_secs(3)).await; }
    for (issue_id, _) in interrupted { reap_stacks(config, issue_id).await; }
}

/// Yarım kalan işin `<önek>-<iş>` ve `<önek>-<iş>-claude` Docker yığınları (önek profilin `artifact_prefix`'i).
async fn reap_stacks(config: &Config, issue_id: &str) {
    let project = format!("{}-{}", config.artifact_prefix(), issue_id.to_lowercase());
    let mut all: Vec<String> = Vec::new();
    for label in [project.clone(), format!("{}-claude", project)] {
        let mut c = docker_command(config);
        c.args(["ps", "-aq", "--filter", &format!("label=com.docker.compose.project={}", label)]);
        all.extend(stdout_within(c, 30).await.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from));
    }
    if !all.is_empty() {
        let mut rm = docker_command(config); rm.arg("rm").arg("-f").args(&all);
        let _ = timeout(Duration::from_secs(120), rm.output()).await;
        for net in [format!("{}_default", project), format!("{}-claude_default", project)] {
            let mut c = docker_command(config); c.args(["network", "rm", &net]);
            let _ = stdout_within(c, 30).await;
        }
    }
}

// ── Kalıntı temizliği (R5) ────────────────────────────────────────────────
// Silme kararı `rules::cleanup_plan`'da; burada yalnız gerçekler toplanır (git, Docker, dosya sistemi, GitLab) ve
// plan uygulanır. Uygulamadan hemen önce her yol yeniden doğrulanır.

/// Aynı anda tek temizlik. Kendiliğinden gelenler (iş temizliği, süpürme) sırayla bekler; arayüzden gelen meşgulse hata alır.
/// (Eskiden yarışı kaybeden sessizce düşüyordu: açılışta iş temizliği süpürmeyi 24 saat erteliyordu.)
static CLEANUP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const SWEEP_EVERY: Duration = Duration::from_secs(24 * 3600);

fn docker_command(config: &Config) -> Command {
    let mut command = Command::new("docker");
    command.stdin(Stdio::null()).kill_on_drop(true);
    claude::set_script_env(&mut command, config, "");
    command
}

async fn command_output(mut command: Command, seconds: u64) -> Result<String, String> {
    let output = timeout(Duration::from_secs(seconds), command.output()).await
        .map_err(|_| "zaman aşımı".to_string())?.map_err(|e| e.to_string())?;
    if !output.status.success() { return Err(tail_chars(String::from_utf8_lossy(&output.stderr).trim(), 300)); }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Docker compose projeleri ve en yeni konteynerlerinin oluşturulma zamanı. Bir konteynerin zamanı okunamazsa
/// projenin zamanı da okunamamış sayılır (silinmez).
async fn compose_stacks(config: &Config) -> Result<Vec<StackInfo>, String> {
    let mut command = docker_command(config);
    command.args(["ps", "-a", "--format", "{{.Label \"com.docker.compose.project\"}}\t{{.CreatedAt}}"]);
    let text = command_output(command, 30).await?;
    let mut stacks: Vec<StackInfo> = Vec::new();
    for line in text.lines() {
        let Some((project, created)) = line.split_once('\t') else { continue };
        if project.trim().is_empty() { continue; }
        let at = parse_docker_created(created);
        match stacks.iter_mut().find(|s| s.project == project) {
            Some(stack) => stack.newest = match (stack.newest, at) { (Some(a), Some(b)) => Some(a.max(b)), _ => None },
            None => stacks.push(StackInfo { project: project.to_string(), newest: at }),
        }
    }
    Ok(stacks)
}

fn modified_utc(meta: &fs::Metadata) -> Option<chrono::DateTime<Utc>> { meta.modified().ok().map(chrono::DateTime::<Utc>::from) }

/// Kökteki `.baseline-*` ve `.bench-*` klasörleri (sembolik bağlar alınmaz).
fn leftover_dirs(root: &Path) -> Vec<LeftoverDir> {
    let Ok(entries) = fs::read_dir(root) else { return Vec::new() };
    entries.filter_map(|e| e.ok()).filter_map(|entry| {
        let name = entry.file_name().to_str()?.to_string();
        if !name.starts_with(".baseline-") && !name.starts_with(".bench-") { return None; }
        let meta = fs::symlink_metadata(entry.path()).ok().filter(|m| m.is_dir())?;
        Some(LeftoverDir { path: root.join(name), modified: modified_utc(&meta) })
    }).collect()
}

/// `<kök>/.<önek>-checks/{review,visual,runs,logs}` girdileri. Klasör ya da alt klasör sembolik bağsa alınmaz.
fn check_entries(root: &Path, prefix: &str) -> Vec<PathBuf> {
    let base = rules::checks_work_dir(root, prefix);
    if !fs::symlink_metadata(&base).is_ok_and(|m| m.is_dir()) { return Vec::new(); }
    let mut out = Vec::new();
    for sub in CHECK_SUBDIRS {
        let dir = base.join(sub);
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) { continue; }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        out.extend(entries.filter_map(|e| e.ok()).filter_map(|e| e.file_name().to_str().map(|n| dir.join(n))));
    }
    out
}

/// `<kök>/.<önek>-checks/npm-cache` alt klasörleri. Ara klasörlerden biri ya da girdi sembolik bağsa alınmaz.
fn npm_cache_entries(root: &Path, prefix: &str) -> Vec<LeftoverDir> {
    let base = rules::checks_work_dir(root, prefix);
    let cache = base.join("npm-cache");
    if !fs::symlink_metadata(&base).is_ok_and(|m| m.is_dir()) || !fs::symlink_metadata(&cache).is_ok_and(|m| m.is_dir()) { return Vec::new(); }
    let Ok(entries) = fs::read_dir(&cache) else { return Vec::new() };
    entries.filter_map(|e| e.ok()).filter_map(|entry| {
        let name = entry.file_name().to_str()?.to_string();
        let meta = fs::symlink_metadata(cache.join(&name)).ok().filter(|m| m.is_dir())?;
        Some(LeftoverDir { path: cache.join(name), modified: modified_utc(&meta) })
    }).collect()
}

/// Slipway veri klasöründeki `checks/` doğrudan girdileri. `checks/` ya da girdi sembolik bağsa alınmaz.
fn app_check_entries(checks: &Path) -> Vec<AppCheckEntry> {
    if checks.as_os_str().is_empty() || !fs::symlink_metadata(checks).is_ok_and(|m| m.is_dir()) { return Vec::new(); }
    let Ok(entries) = fs::read_dir(checks) else { return Vec::new() };
    entries.filter_map(|e| e.ok()).filter_map(|entry| {
        let name = entry.file_name().to_str()?.to_string();
        let meta = fs::symlink_metadata(checks.join(&name)).ok().filter(|m| !m.file_type().is_symlink())?;
        Some(AppCheckEntry { path: checks.join(name), is_dir: meta.is_dir(), modified: modified_utc(&meta) })
    }).collect()
}

/// Bitmemiş işlerin worktree'sindeki npm önbellek anahtarları (ör. `frontend/node_modules/.slipway-key`).
fn npm_active_keys(profile: &profile::ProjectProfile, jobs: &[Job]) -> Vec<String> {
    let Some(key_path) = &profile.frontend_key_path else { return Vec::new() };
    let mut keys = Vec::new();
    for job in jobs.iter().filter(|j| !matches!(j.status.as_str(), "done" | "closed") && !j.worktree.trim().is_empty()) {
        let Ok(text) = fs::read_to_string(Path::new(&job.worktree).join(key_path)) else { continue };
        let key = text.trim().to_string();
        // Yalnız tamamlanmış girdi adı anahtar olabilir (`.tmp`/`.del-*` değil).
        if npm_cache_key_valid(&key) && !keys.contains(&key) { keys.push(key); }
    }
    keys
}

/// Akışta iş var mı (uygulama anında yeniden sorulur): Slipway bir adım koşuyor ya da bir kayıt akış durumunda.
fn any_flowing(core: &Core) -> bool {
    !core.active.lock().unwrap().is_empty() || !core.cancels.lock().unwrap().is_empty()
        || core.jobs.lock().unwrap().iter().any(|j| ACTIVE_STATUSES.contains(&j.status.as_str()))
}

/// Klasörün diskteki boyutu (`du -sk`); okunamazsa 0.
async fn disk_bytes(path: &Path) -> u64 {
    let mut command = Command::new("du");
    command.arg("-sk").arg(path).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let Ok(Ok(output)) = timeout(Duration::from_secs(120), command.output()).await else { return 0 };
    String::from_utf8_lossy(&output.stdout).split_whitespace().next().and_then(|k| k.parse::<u64>().ok()).unwrap_or(0) * 1024
}

fn valid_sha(sha: &str) -> bool { sha.len() >= 7 && sha.len() <= 64 && sha.chars().all(|c| c.is_ascii_hexdigit()) }

/// Worktree klasörünün `.git` dosyası ayarlı ana klonun `.git/worktrees/<ad>` kaydını gösteriyor, `.git/worktrees`
/// duruyor ama `<ad>` kaydı yok (salt okuma). Ana klon taşındıysa, disk bağlı değilse ya da kayıt başka bir klonu
/// gösteriyorsa yetim sayılmaz (`git worktree repair` ile kurtarılabilir). `.git` klasörse, sembolik bağsa ya da
/// okunamazsa da yetim sayılmaz (olağan, temkinli yol sürer).
fn orphan_worktree(path: &Path, repo: &Path) -> bool {
    let dot_git = path.join(".git");
    let Ok(meta) = fs::symlink_metadata(&dot_git) else { return false };
    if !meta.is_file() || meta.len() > 4096 { return false; }
    let Ok(text) = fs::read_to_string(&dot_git) else { return false };
    let Some(target) = gitdir_target(path, &text) else { return false };
    let Some(registry) = target.parent() else { return false };
    let expected = repo.join(".git").join("worktrees");
    if !fs::symlink_metadata(&expected).is_ok_and(|m| m.is_dir()) { return false; }
    match (fs::canonicalize(registry), fs::canonicalize(&expected)) { (Ok(a), Ok(b)) if a == b => {}, _ => return false }
    matches!(fs::symlink_metadata(&target), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Klasör kendi git worktree'si mi (üst klasördeki başka bir depoya düşmemek için).
async fn own_worktree(path: &Path) -> bool {
    if !path.join(".git").exists() { return false; }
    let Ok(top) = git(path, &["rev-parse", "--show-toplevel"]).await else { return false };
    fs::canonicalize(top.trim()).ok().as_deref() == Some(path)
}

struct CleanupScan { input: CleanupInput, mr_iids: Vec<u64>, notes: Vec<String> }

/// Ağsız ve salt okuma: iş kayıtları, worktree'ler, yerel dallar, Docker yığınları, taban/ölçüm klasörleri, kontrol
/// dosyaları. MR durumu henüz bilinmiyor; `mr_iids` GitLab'e sorulması gerekenler (kalıntısı olan bitmiş işler).
async fn cleanup_scan(config: &Config, data_dir: &Path, jobs: &[Job], busy: &HashSet<String>, state_ok: bool, only_issue: Option<&str>) -> Result<CleanupScan, String> {
    let root = fs::canonicalize(config.workspace.workspace_root.trim()).map_err(|e| format!("Worktree kökü okunamadı: {}", e))?;
    let repo = fs::canonicalize(config.workspace.repo_path.trim()).map_err(|e| format!("Ana klon okunamadı: {}", e))?;
    let mut notes = Vec::new();
    let stacks = match compose_stacks(config).await {
        Ok(stacks) => stacks,
        Err(error) => { notes.push(format!("Docker okunamadı, yığınlara dokunulmadı: {}", error)); Vec::new() }
    };
    let dirs = leftover_dirs(&root);
    let prefix = config.artifact_prefix().to_string();
    let check_files = check_entries(&root, &prefix);
    let npm_cache = npm_cache_entries(&root, &prefix);
    let npm_active_keys = npm_active_keys(config.profile(), jobs);
    // Veri klasörü okunamazsa `checks/` girdisi alınmaz (hiçbiri silinmez).
    let app_checks_dir = fs::canonicalize(data_dir).map(|d| d.join("checks")).unwrap_or_default();
    let app_checks = app_check_entries(&app_checks_dir);
    let mut cleanup_jobs = Vec::new();
    for job in jobs {
        let worktree_real = if job.worktree.trim().is_empty() { None } else { fs::canonicalize(&job.worktree).ok() };
        let orphan = worktree_real.as_deref().is_some_and(|wt| orphan_worktree(wt, &repo));
        let branch_exists = !job.branch.is_empty() && !job.branch.starts_with('-')
            && git(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", job.branch)]).await.is_ok();
        cleanup_jobs.push(CleanupJob {
            issue_id: job.issue_id.clone(), status: job.status.clone(), worktree: job.worktree.clone(), worktree_real,
            branch: job.branch.clone(), branch_exists, mr_iid: job.mr_iid, mr: MrState::Unknown,
            busy: busy.contains(&job.id), dirty: None, unpushed: None,
            orphan,
        });
    }
    // Kalıntısı olan işin BÜTÜN kayıtlarının MR'ı sorulur: kalıntısız eski kaydın MR'ı Unknown kalırsa iş hiç temizlenmezdi.
    let mut mr_iids: Vec<u64> = Vec::new();
    for issue_id in issues_with_leftovers(&cleanup_jobs, only_issue, |job| has_leftovers(job, &stacks, &check_files, &root, &prefix)) {
        for job in cleanup_jobs.iter().filter(|j| j.issue_id == issue_id) {
            if let Some(iid) = job.mr_iid { if !mr_iids.contains(&iid) { mr_iids.push(iid); } }
        }
    }
    let input = CleanupInput {
        root, repo, prefix, state_ok, jobs: cleanup_jobs, stacks, dirs, check_files, npm_cache, npm_active_keys, app_checks_dir, app_checks, bench_enabled: config.benchmark_enabled(),
        now: Utc::now(), only_issue: only_issue.map(str::to_string),
    };
    Ok(CleanupScan { input, mr_iids, notes })
}

/// GitLab'den MR durumu ve son commit'i. Okunamayan MR haritada yer almaz (planda `Unknown`, dokunulmaz).
async fn fetch_mr_states(core: &Core, config: &Config, iids: &[u64]) -> HashMap<u64, (MrState, Option<String>)> {
    let mut states = HashMap::new();
    let Ok(gl) = core.host(config) else { return states };
    for &iid in iids {
        if let Ok(value) = gl.change(iid).await {
            if value.number != iid { continue; }
            states.insert(iid, (MrState::from_change(&value.state), value.head_sha.filter(|s| valid_sha(s))));
        }
    }
    states
}

/// MR'ı birleşmiş/kapalı işlerde kirli ağaç ve push edilmemiş commit (salt okuma; `--no-optional-locks`).
async fn cleanup_probe(input: &mut CleanupInput, mrs: &HashMap<u64, (MrState, Option<String>)>) {
    let repo = input.repo.clone();
    for job in input.jobs.iter_mut() {
        let Some((state, sha)) = job.mr_iid.and_then(|iid| mrs.get(&iid)) else { continue };
        job.mr = *state;
        if !matches!(state, MrState::Merged | MrState::Closed) { continue; }
        job.dirty = match &job.worktree_real {
            Some(wt) if own_worktree(wt).await => git(wt, &["--no-optional-locks", "status", "--porcelain"]).await.ok().map(|s| !s.trim().is_empty()),
            Some(_) => None,
            None => Some(false),
        };
        let head = match (&job.worktree_real, job.branch_exists) {
            (Some(wt), _) => Some((wt.clone(), "HEAD".to_string())),
            (None, true) => Some((repo.clone(), format!("refs/heads/{}", job.branch))),
            (None, false) => None,
        };
        job.unpushed = match (head, sha) {
            (None, _) => Some(false),
            (Some(_), None) => None,
            (Some((dir, head)), Some(sha)) => git(&dir, &["--no-optional-locks", "rev-list", "--count", &format!("{}..{}", sha, head)]).await.ok()
                .and_then(|n| n.trim().parse::<u64>().ok()).map(|n| n > 0),
        };
    }
}

/// Silinmeden önce kaydedilmemiş işin yaması: durum, MR'da olmayan commit'ler, izlenen dosyaların farkı ve
/// izlenmeyen dosyalar. Herhangi bir parça okunamazsa hata döner; çağıran o zaman silmez.
async fn save_leftover_patch(data_dir: &Path, config: &Config, input: &CleanupInput, removal: &WorktreeRemoval, sha: Option<&str>) -> Result<PathBuf, String> {
    let (dir, head) = match (&removal.path, &removal.branch) {
        (Some(wt), _) => {
            if !own_worktree(wt).await { return Err("worktree'nin git kaydı okunamadı".into()); }
            (wt.clone(), "HEAD".to_string())
        }
        (None, Some(branch)) => (input.repo.clone(), format!("refs/heads/{}", branch)),
        (None, None) => return Err("yamalanacak bir şey yok".into()),
    };
    let reference = match sha.filter(|s| valid_sha(s)) {
        Some(sha) if git(&dir, &["cat-file", "-e", &format!("{}^{{commit}}", sha)]).await.is_ok() => sha.to_string(),
        _ => git(&dir, &["merge-base", &format!("origin/{}", config.workspace.base_branch), &head]).await?.trim().to_string(),
    };
    let mut text = format!("# Slipway kalıntı yaması: {}\n# Tarih: {}\n# Konum: {}\n# Karşılaştırma: {}..{}\n\n",
        removal.issue_id, Utc::now().to_rfc3339(), dir.display(), reference, head);
    if removal.path.is_some() {
        text.push_str("## git status\n");
        text.push_str(&git(&dir, &["--no-optional-locks", "status", "--porcelain=v1", "-b"]).await?);
    }
    text.push_str("\n## MR'da olmayan commit'ler\n");
    text.push_str(&git(&dir, &["log", "--oneline", &format!("{}..{}", reference, head)]).await?);
    text.push_str("\n## Fark\n");
    let diff = if removal.path.is_some() { git(&dir, &["diff", "--binary", &reference]).await? }
        else { git(&dir, &["diff", "--binary", &reference, &head]).await? };
    text.push_str(&diff);
    if removal.path.is_some() {
        let untracked = git(&dir, &["ls-files", "--others", "--exclude-standard", "-z"]).await?;
        for (index, file) in untracked.split('\0').filter(|f| !f.is_empty()).enumerate() {
            if index >= 300 { text.push_str("\n# izlenmeyen dosya sınırı (300) aşıldı; kalanlar yamada yok\n"); break; }
            let size = fs::symlink_metadata(dir.join(file)).map(|m| m.len()).unwrap_or(0);
            if size > 2 * 1024 * 1024 { text.push_str(&format!("\n# izlenmeyen büyük dosya atlandı: {} ({} bayt)\n", file, size)); continue; }
            let mut command = Command::new("git");
            command.arg("-C").arg(&dir).args(["diff", "--no-index", "--binary", "--", "/dev/null", file]).stdin(Stdio::null()).kill_on_drop(true);
            let output = timeout(Duration::from_secs(60), command.output()).await.map_err(|_| "git diff zaman aşımı".to_string())?.map_err(|e| e.to_string())?;
            // --no-index fark bulunca 1 ile çıkar; 1'den büyüğü hatadır.
            if output.status.code().is_none_or(|c| c > 1) { return Err(format!("izlenmeyen dosya okunamadı: {}", file)); }
            text.push_str(&String::from_utf8_lossy(&output.stdout));
        }
        // Git'in yok saydığı dosyalar (.env, yerel ayar) yamaya girmez, klasörle silinir: en azından adları kalsın.
        let ignored = git(&dir, &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"]).await.unwrap_or_default();
        let names: Vec<&str> = ignored.split('\0').filter(|f| !f.is_empty()).collect();
        if !names.is_empty() {
            text.push_str("\n## Yok sayılan dosyalar (içerikleri yamada yok, klasörle silinir)\n");
            for name in names.iter().take(200) { text.push_str(&format!("# {}\n", name)); }
            if names.len() > 200 { text.push_str(&format!("# ... {} girdi daha\n", names.len() - 200)); }
        }
    }
    let checks = data_dir.join("checks");
    fs::create_dir_all(&checks).map_err(|e| e.to_string())?;
    let mut target = checks.join(format!("{}-kalinti.patch", removal.issue_id));
    if target.exists() { target = checks.join(format!("{}-kalinti-{}.patch", removal.issue_id, Utc::now().format("%Y%m%d%H%M%S"))); }
    fs::write(&target, text).map_err(|e| e.to_string())?;
    Ok(target)
}

/// Git kaydı kayıp worktree'nin arşivi: `checks/<iş>-kalinti.tar.gz`. Arşiv yazılamaz ya da okunamazsa hata döner;
/// çağıran o zaman silmez.
async fn save_leftover_archive(data_dir: &Path, input: &CleanupInput, removal: &WorktreeRemoval) -> Result<PathBuf, String> {
    let Some(wt) = &removal.path else { return Err("arşivlenecek klasör yok".into()) };
    if !is_job_worktree_path(&input.root, &input.repo, wt, &removal.issue_id) { return Err("yol doğrulanamadı".into()); }
    if fs::canonicalize(wt).ok().as_deref() != Some(wt.as_path()) { return Err(format!("yol değişti: {}", wt.display())); }
    let (Some(parent), Some(name)) = (wt.parent(), wt.file_name()) else { return Err("yol doğrulanamadı".into()) };
    let checks = data_dir.join("checks");
    fs::create_dir_all(&checks).map_err(|e| e.to_string())?;
    let mut target = checks.join(format!("{}-kalinti.tar.gz", removal.issue_id));
    if fs::symlink_metadata(&target).is_ok() {
        target = checks.join(format!("{}-kalinti-{}.tar.gz", removal.issue_id, Utc::now().format("%Y%m%d%H%M%S")));
    }
    write_dir_archive(parent, name, &target).await?;
    Ok(target)
}

/// Yalnız yeniden kurulabilen bağımlılık klasörleri alınmaz. Bu adlar her derinlikte eşleşir; `build`, `dist`,
/// `target` gibi kaynak da olabilen adlar bilerek listede yok.
const ARCHIVE_SKIP: &[&str] = &["node_modules", ".venv", "__pycache__"];

/// `<parent>/<name>` klasörünü `target`'a tar.gz olarak yazar (tar sembolik bağları izlemez), ardından `tar -tzf` ile
/// okuyup klasörün kendisinin arşivde olduğunu doğrular. Herhangi bir adım tutmazsa yarım arşivi siler ve hata döner.
async fn write_dir_archive(parent: &Path, name: &std::ffi::OsStr, target: &Path) -> Result<(), String> {
    async fn tar(args: Vec<&std::ffi::OsStr>) -> Result<String, String> {
        let mut command = Command::new(platform::tar_program());
        command.args(args).stdin(Stdio::null()).kill_on_drop(true);
        match timeout(Duration::from_secs(600), command.output()).await {
            Err(_) => Err("tar zaman aşımı".to_string()),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok(output)) if !output.status.success() => Err(format!("tar: {}", tail_chars(String::from_utf8_lossy(&output.stderr).trim(), 300))),
            Ok(Ok(output)) => Ok(String::from_utf8_lossy(&output.stdout).to_string()),
        }
    }
    let mut args: Vec<&std::ffi::OsStr> = vec!["-czf".as_ref(), target.as_os_str()];
    for skip in ARCHIVE_SKIP { args.push("--exclude".as_ref()); args.push(skip.as_ref()); }
    args.extend(["-C".as_ref(), parent.as_os_str(), name]);
    let result = async {
        tar(args).await?;
        let listing = tar(vec!["-tzf".as_ref(), target.as_os_str()]).await?;
        let root = format!("{}/", name.to_string_lossy());
        if !listing.lines().any(|line| line == root || line.starts_with(&root)) { return Err("arşiv boş ya da klasörü içermiyor".to_string()); }
        Ok(())
    }.await;
    if result.is_err() { let _ = fs::remove_file(target); }
    result
}

/// Compose projesinin konteynerleri, birimleri ve ağları (etiketle, compose dosyasından bağımsız).
async fn compose_down(config: &Config, project: &str) -> Result<(), String> {
    let label = format!("label=com.docker.compose.project={}", project);
    let list = |kind: &'static [&'static str]| { let mut c = docker_command(config); c.args(kind).args(["--filter", &label]); c };
    let ids = command_output(list(&["ps", "-aq"]), 30).await?;
    let ids: Vec<&str> = ids.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if !ids.is_empty() { let mut c = docker_command(config); c.args(["rm", "-f", "-v"]).args(&ids); command_output(c, 120).await?; }
    let volumes = command_output(list(&["volume", "ls", "-q"]), 30).await.unwrap_or_default();
    let volumes: Vec<&str> = volumes.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if !volumes.is_empty() { let mut c = docker_command(config); c.args(["volume", "rm"]).args(&volumes); let _ = command_output(c, 60).await; }
    let networks = command_output(list(&["network", "ls", "-q"]), 30).await.unwrap_or_default();
    let networks: Vec<&str> = networks.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if !networks.is_empty() { let mut c = docker_command(config); c.args(["network", "rm"]).args(&networks); let _ = command_output(c, 60).await; }
    Ok(())
}

/// Doğrulanmış klasörü siler: önce git worktree kaydıyla, kalan izlenmeyen dosyalar için ardından klasörü.
/// Kanonik yol değiştiyse (arada sembolik bağ olduysa) silmez.
async fn remove_worktree_dir(repo: &Path, path: &Path) -> Result<(), String> {
    if fs::canonicalize(path).ok().as_deref() != Some(path) { return Err(format!("yol değişti, silinmedi: {}", path.display())); }
    let path_text = path.to_string_lossy().to_string();
    let _ = git(repo, &["worktree", "remove", "--force", &path_text]).await;
    if fs::symlink_metadata(path).is_ok() {
        if fs::canonicalize(path).ok().as_deref() != Some(path) { return Err(format!("yol değişti, silinmedi: {}", path.display())); }
        fs::remove_dir_all(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    }
    Ok(())
}

/// Uygulama sırasında yeniden: işin bütün kayıtları hâlâ bitmiş ve Slipway o iş için adım koşmuyor.
fn issue_still_finished(core: &Core, issue_id: &str) -> bool {
    let busy: HashSet<String> = core.active.lock().unwrap().iter().cloned().chain(core.cancels.lock().unwrap().keys().cloned()).collect();
    core.jobs.lock().unwrap().iter().filter(|j| j.issue_id == issue_id)
        .all(|j| matches!(j.status.as_str(), "done" | "closed") && !busy.contains(&j.id))
}

async fn cleanup_apply(core: &Core, config: &Config, input: &CleanupInput, plan: &CleanupPlan, mrs: &HashMap<u64, (MrState, Option<String>)>, summary: &mut CleanupSummary) {
    for project in &plan.stacks {
        let owner = input.jobs.iter().find(|j| { let p = compose_project(&input.prefix, &j.issue_id); *project == p || *project == format!("{}-claude", p) });
        if owner.is_some_and(|j| !issue_still_finished(core, &j.issue_id)) { summary.kept.push(format!("{}: iş yeniden başladı", project)); continue; }
        match compose_down(config, project).await {
            Ok(()) => summary.stacks.push(project.clone()),
            Err(error) => summary.errors.push(format!("{}: {}", project, error)),
        }
    }
    for removal in &plan.worktrees {
        if !issue_still_finished(core, &removal.issue_id) { summary.kept.push(format!("{}: iş yeniden başladı", removal.issue_id)); continue; }
        let sha = input.jobs.iter().filter(|j| j.issue_id == removal.issue_id).filter_map(|j| j.mr_iid).filter_map(|iid| mrs.get(&iid)).find_map(|(_, sha)| sha.clone());
        let saved = match removal.save {
            LeftoverSave::Nothing => None,
            LeftoverSave::Patch => Some(save_leftover_patch(&core.data_dir, config, input, removal, sha.as_deref()).await.map_err(|e| ("yama", e))),
            LeftoverSave::Archive => Some(save_leftover_archive(&core.data_dir, input, removal).await.map_err(|e| ("arşiv", e))),
        };
        match saved {
            None => {}
            Some(Ok(path)) => summary.patches.push(path.to_string_lossy().to_string()),
            Some(Err((kind, error))) => { summary.errors.push(format!("{}: {} saklanamadı, silinmedi ({})", removal.issue_id, kind, error)); continue; }
        }
        if let Some(path) = &removal.path {
            if !is_job_worktree_path(&input.root, &input.repo, path, &removal.issue_id) { summary.errors.push(format!("{}: yol doğrulanamadı", removal.issue_id)); continue; }
            let bytes = disk_bytes(path).await;
            // Yama ve `du` sürerken iş yeniden başlamış olabilir (`prepare` var olan worktree'yi kullanır): silmeden hemen önce yeniden sorulur.
            if !issue_still_finished(core, &removal.issue_id) { summary.kept.push(format!("{}: iş yeniden başladı", removal.issue_id)); continue; }
            if let Err(error) = remove_worktree_dir(&input.repo, path).await { summary.errors.push(format!("{}: {}", removal.issue_id, error)); continue; }
            summary.bytes += bytes;
            summary.worktrees.push(removal.issue_id.clone());
        }
        let _ = git(&input.repo, &["worktree", "prune"]).await;
        if removal.branch.is_some() && !issue_still_finished(core, &removal.issue_id) { summary.kept.push(format!("{}: iş yeniden başladı", removal.issue_id)); continue; }
        if let Some(branch) = &removal.branch {
            match git(&input.repo, &["branch", "-D", branch]).await {
                Ok(_) => summary.branches.push(branch.clone()),
                Err(error) => summary.errors.push(format!("{}: dal silinemedi ({})", removal.issue_id, error)),
            }
        }
    }
    for dir in &plan.dirs {
        let name = direct_child_name(&input.root, dir).unwrap_or_default();
        if !name.starts_with(".baseline-") && !name.starts_with(".bench-") { summary.errors.push(format!("{}: yol doğrulanamadı", dir.display())); continue; }
        let bytes = disk_bytes(dir).await;
        match remove_worktree_dir(&input.repo, dir).await {
            Ok(()) => { summary.bytes += bytes; summary.dirs.push(name.to_string()); }
            Err(error) => summary.errors.push(error),
        }
    }
    if !plan.dirs.is_empty() { let _ = git(&input.repo, &["worktree", "prune"]).await; }
    // `checks/` girdileri: plan bitmiş işler için yapıldı; arada etkinleşen işin girdisine dokunulmaz.
    let active_now: Vec<String> = {
        let busy: HashSet<String> = core.active.lock().unwrap().iter().cloned().chain(core.cancels.lock().unwrap().keys().cloned()).collect();
        core.jobs.lock().unwrap().iter().filter(|j| busy.contains(&j.id) || !matches!(j.status.as_str(), "done" | "closed")).map(|j| j.issue_id.clone()).collect()
    };
    for entry in &plan.app_checks {
        let Some(name) = direct_child_name(&input.app_checks_dir, entry) else { summary.errors.push(format!("{}: yol doğrulanamadı", entry.display())); continue };
        if protected_check_name(name) { summary.errors.push(format!("{}: korunan dosya, silinmedi", entry.display())); continue; }
        if active_now.iter().any(|issue| name == issue || name.starts_with(&format!("{}-", issue))) { continue; }
        if !fs::symlink_metadata(&input.app_checks_dir).is_ok_and(|m| m.is_dir()) { break; }
        let removed = match fs::symlink_metadata(entry) {
            Ok(meta) if meta.file_type().is_symlink() => { summary.errors.push(format!("{}: sembolik bağ, silinmedi", entry.display())); continue; }
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(entry),
            Ok(_) => fs::remove_file(entry),
            Err(_) => continue,
        };
        match removed { Ok(()) => summary.check_files += 1, Err(error) => summary.errors.push(format!("{}: {}", entry.display(), error)) }
    }
    let npm_base = rules::checks_work_dir(&input.root, &input.prefix);
    let npm_cache = npm_base.join("npm-cache");
    for dir in &plan.npm_cache {
        // Plan akış boşken yapıldı; arada iş başladıysa (deps.sh önbellekten kopyalıyor olabilir) dokunulmaz.
        if any_flowing(core) { summary.kept.push("npm önbelleği: akışta iş başladı, sonraki süpürmeye kaldı.".into()); break; }
        let name = direct_child_name(&npm_cache, dir).unwrap_or_default();
        let real_dirs = [&npm_base, &npm_cache, dir].iter().all(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()));
        if npm_cache_entry(name).is_none() || !real_dirs { summary.errors.push(format!("{}: yol doğrulanamadı", dir.display())); continue; }
        let bytes = disk_bytes(dir).await;
        // Önce aynı klasörde `.del-<zaman>` adına çekilir (atomik): silme saniyeler sürse de deps.sh yarım ağacı kopyalayamaz.
        // Yarıda kalırsa sonraki süpürme `.del-*` girdisini siler.
        let doomed = match npm_cache_doomed_name(name, Utc::now().timestamp_millis()) {
            None => dir.clone(),
            Some(new_name) => {
                if any_flowing(core) { summary.kept.push("npm önbelleği: akışta iş başladı, sonraki süpürmeye kaldı.".into()); break; }
                let doomed = npm_cache.join(new_name);
                if let Err(error) = fs::rename(dir, &doomed) { summary.errors.push(format!("{}: {}", dir.display(), error)); continue; }
                doomed
            }
        };
        if direct_child_name(&npm_cache, &doomed).and_then(npm_cache_entry).is_none() { summary.errors.push(format!("{}: yol doğrulanamadı", doomed.display())); continue; }
        match fs::remove_dir_all(&doomed) {
            Ok(()) => { summary.bytes += bytes; summary.dirs.push(format!("npm-cache/{}", name)); }
            Err(error) => summary.errors.push(format!("{}: {}", doomed.display(), error)),
        }
    }
    for file in &plan.check_files {
        let Some(parent) = file.parent() else { continue };
        let inside = parent.parent() == Some(rules::checks_work_dir(&input.root, &input.prefix).as_path());
        if !inside { summary.errors.push(format!("{}: yol doğrulanamadı", file.display())); continue; }
        let removed = match fs::symlink_metadata(file) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(file),
            Ok(_) => fs::remove_file(file),
            Err(_) => continue,
        };
        match removed { Ok(()) => summary.check_files += 1, Err(error) => summary.errors.push(format!("{}: {}", file.display(), error)) }
    }
}

/// Kalıntı temizliği ya da önizlemesi (`dry_run`). Aynı anda tek temizlik koşar.
async fn run_cleanup(app: &AppHandle, core: &Arc<Core>, only_issue: Option<String>, dry_run: bool, wait: bool) -> Result<CleanupSummary, String> {
    let guard = if wait { CLEANUP_LOCK.lock().await }
        else { CLEANUP_LOCK.try_lock().map_err(|_| "Kalıntı temizliği zaten sürüyor.".to_string())? };
    let result = cleanup_once(core, only_issue.as_deref(), dry_run).await;
    drop(guard);
    let (summary, orphans) = result?;
    if !dry_run {
        // Git kaydı kayıp ama MR açık ya da durumu okunamadığı için dokunulmayan worktree: iş başına günde bir uyarı.
        let now = Utc::now();
        for issue_id in orphans {
            let job_id = core.jobs.lock().unwrap().iter().rev().find(|j| j.issue_id == issue_id).map(|j| j.id.clone());
            let Some(job_id) = job_id else { continue };
            let due = { let mut warned = core.orphan_warned.lock().unwrap();
                let due = orphan_warning_due(warned.get(&job_id).copied(), now);
                if due { warned.insert(job_id.clone(), now); }
                due };
            if due { append_log(app, core, &job_id, "Uyarı: worktree klasörünün git kaydı kayıp; MR açık ya da durumu okunamadığı için klasöre dokunulmadı.".into()); }
        }
        let jobs: Vec<(String, String)> = core.jobs.lock().unwrap().iter().map(|j| (j.id.clone(), j.issue_id.clone())).collect();
        let prefix = core.config.lock().unwrap().artifact_prefix().to_string();
        for (job_id, issue_id) in jobs {
            let mut parts = Vec::new();
            if summary.worktrees.contains(&issue_id) { parts.push("worktree".to_string()); }
            let project = compose_project(&prefix, &issue_id);
            let stacks: Vec<&String> = summary.stacks.iter().filter(|s| **s == project || **s == format!("{}-claude", project)).collect();
            if !stacks.is_empty() { parts.push(format!("yığın {}", stacks.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))); }
            if let Some(patch) = summary.patches.iter().find(|p| Path::new(p).file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&format!("{}-kalinti", issue_id)))) {
                let kind = if patch.ends_with(".tar.gz") { "klasör arşivi" } else { "kaydedilmemiş iş yaması" };
                parts.push(format!("{}: {}", kind, patch));
            }
            if !parts.is_empty() { append_log(app, core, &job_id, format!("Kalıntı temizlendi: {}.", parts.join("; "))); }
        }
    }
    if only_issue.is_none() || !dry_run { *core.last_cleanup.lock().unwrap() = Some(summary.clone()); }
    publish(app, core);
    Ok(summary)
}

async fn cleanup_once(core: &Core, only_issue: Option<&str>, dry_run: bool) -> Result<(CleanupSummary, Vec<String>), String> {
    let config = core.config.lock().unwrap().clone();
    let jobs = core.jobs.lock().unwrap().clone();
    let busy: HashSet<String> = core.active.lock().unwrap().iter().cloned().chain(core.cancels.lock().unwrap().keys().cloned()).collect();
    let mut scan = cleanup_scan(&config, &core.data_dir, &jobs, &busy, core.state_ok, only_issue).await?;
    let mrs = fetch_mr_states(core, &config, &scan.mr_iids).await;
    cleanup_probe(&mut scan.input, &mrs).await;
    // Toplama sırasında bir iş başladıysa (görev ya da durum değişti) güncel hâl esas alınır.
    let now_busy: HashSet<String> = core.active.lock().unwrap().iter().cloned().chain(core.cancels.lock().unwrap().keys().cloned()).collect();
    let statuses: HashMap<String, (String, String)> = core.jobs.lock().unwrap().iter().map(|j| (j.id.clone(), (j.issue_id.clone(), j.status.clone()))).collect();
    for (job, record) in scan.input.jobs.iter_mut().zip(jobs.iter()) {
        if now_busy.contains(&record.id) { job.busy = true; }
        match statuses.get(&record.id) { Some((_, status)) => job.status = status.clone(), None => job.busy = true }
    }
    let plan = cleanup_plan(&scan.input);
    let mut summary = CleanupSummary { at: Utc::now().to_rfc3339(), dry_run, kept: plan.kept.clone(), errors: scan.notes.clone(), ..Default::default() };
    if dry_run {
        for w in plan.worktrees.iter() {
            let Some(path) = &w.path else { continue };
            let note = match w.save {
                LeftoverSave::Nothing => "",
                LeftoverSave::Archive => " (git kaydı kayıp: önce klasör arşivi)",
                LeftoverSave::Patch if own_worktree(path).await => " (önce yama)",
                LeftoverSave::Patch => " (git kaydı okunamadı: yama alınamaz, silinmez)",
            };
            if !note.contains("silinmez") { summary.bytes += disk_bytes(path).await; }
            summary.worktrees.push(format!("{}{}", w.issue_id, note));
        }
        summary.branches = plan.worktrees.iter().filter_map(|w| w.branch.clone()).collect();
        summary.stacks = plan.stacks.clone();
        summary.dirs = plan.dirs.iter().filter_map(|d| d.file_name().and_then(|n| n.to_str()).map(str::to_string)).collect();
        summary.check_files = plan.check_files.len() + plan.app_checks.len();
        for path in &plan.dirs { summary.bytes += disk_bytes(path).await; }
        for path in &plan.npm_cache {
            summary.bytes += disk_bytes(path).await;
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) { summary.dirs.push(format!("npm-cache/{}", name)); }
        }
    } else {
        cleanup_apply(core, &config, &scan.input, &plan, &mrs, &mut summary).await;
        // Günlük süpürmede, Docker okunabildiyse (yığın kalıntısı bilinsin): bitmiş eski işler arşive taşınır.
        if only_issue.is_none() && archive_allowed(core.state_ok, scan.notes.is_empty(), core.issues_synced.load(Ordering::SeqCst)) {
            let input = &scan.input;
            let listed: HashSet<String> = core.issues.lock().unwrap().iter().map(|i| i.id.clone()).collect();
            let candidates: Vec<ArchiveCandidate> = jobs.iter().zip(input.jobs.iter()).map(|(record, job)| ArchiveCandidate {
                id: record.id.clone(), issue_id: record.issue_id.clone(), status: job.status.clone(), updated_at: record.updated_at.clone(),
                busy: job.busy, leftovers: has_leftovers(job, &input.stacks, &input.check_files, &input.root, &input.prefix), wait_for: record.wait_for.clone(),
                listed: listed.contains(&record.issue_id),
            }).collect();
            let ids = archivable_jobs(&candidates, Utc::now());
            if !ids.is_empty() {
                match archive_jobs(core, &ids) {
                    Ok(issues) => summary.archived = issues,
                    Err(error) => summary.errors.push(format!("İş kayıtları arşive taşınamadı: {}", error)),
                }
            }
        }
    }
    Ok((summary, plan.orphans_kept))
}

/// Seçilen iş kayıtlarını önce `state-archive.jsonl`'a ekler (satır başı bir iş), sonra kalanlarla state.json'u yazar.
/// Uygulama anında yeniden sorulur: işin bütün kayıtları hâlâ bitmiş ve boşta değilse o iş taşınmaz.
fn archive_jobs(core: &Core, ids: &[String]) -> Result<Vec<String>, String> {
    let busy: HashSet<String> = core.active.lock().unwrap().iter().cloned().chain(core.cancels.lock().unwrap().keys().cloned()).collect();
    let archive_path = core.data_dir.join("state-archive.jsonl");
    let state_path = core.data_dir.join("state.json");
    let _save = STATE_SAVE.lock().unwrap_or_else(|e| e.into_inner());
    let known_ids = core.known_ids.lock().unwrap().clone();
    let reopened_mrs = core.reopened_mrs.lock().unwrap().clone();
    let codex_limited_until = core.codex_limited_until.lock().unwrap().clone();
    let approved_profiles = core.approved_profiles.lock().unwrap().clone();
    let initialized = core.initialized.load(Ordering::SeqCst);
    let mut jobs = core.jobs.lock().unwrap();
    let unfinished: HashSet<String> = jobs.iter().filter(|j| busy.contains(&j.id) || !matches!(j.status.as_str(), "done" | "closed"))
        .map(|j| j.issue_id.clone()).collect();
    let moved = archive_then_remove(&mut jobs, |j| ids.contains(&j.id) && !unfinished.contains(&j.issue_id),
        |moved| {
            let mut text = String::new();
            for job in moved { text.push_str(&serde_json::to_string(job).map_err(|e| e.to_string())?); text.push('\n'); }
            append_lines(&archive_path, &text)
        },
        |kept| save_json(&state_path, &Persisted { initialized, known_ids, jobs: kept.to_vec(), reopened_mrs, codex_limited_until, approved_profiles: approved_profiles.clone() }))?;
    let mut issues: Vec<String> = Vec::new();
    for job in moved { if !issues.contains(&job.issue_id) { issues.push(job.issue_id); } }
    Ok(issues)
}

/// MR'ı kapanan işlerin kalıntıları, sırayla (aynı anda tek temizlik).
fn spawn_cleanup(app: &AppHandle, core: &Arc<Core>, issues: Vec<String>) {
    let (app, core) = (app.clone(), core.clone());
    tauri::async_runtime::spawn(async move {
        for issue_id in issues {
            if let Err(error) = run_cleanup(&app, &core, Some(issue_id.clone()), false, true).await { eprintln!("kalıntı temizliği {}: {}", issue_id, error); }
        }
    });
}

/// Açılıştan sonraki ilk eşitlemede ve günde bir tam süpürme (`cleanup_enabled`).
fn sweep_if_due(app: &AppHandle, core: &Arc<Core>) {
    if !core.config.lock().unwrap().flow.cleanup_enabled { return; }
    {
        let mut last = core.last_sweep.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < SWEEP_EVERY) { return; }
        *last = Some(std::time::Instant::now());
    }
    let (app, core) = (app.clone(), core.clone());
    tauri::async_runtime::spawn(async move {
        if let Err(error) = run_cleanup(&app, &core, None, false, true).await { eprintln!("kalıntı süpürmesi: {}", error); }
    });
}

#[tauri::command]
async fn cleanup_leftovers(app: AppHandle, core: State<'_, Arc<Core>>, dry_run: bool) -> Result<Dashboard, String> {
    let core = core.inner().clone();
    run_cleanup(&app, &core, None, dry_run, false).await?;
    Ok(snapshot(&core))
}

async fn acquire_slot(core: &Core, job_id: &str, cancel: &AtomicBool) -> Result<(), String> {
    loop {
        if let Err(e) = check_cancel(cancel) {
            core.slot_queue.lock().unwrap().retain(|id| id != job_id);
            return Err(e);
        }
        let taken = {
            let mut active = core.active.lock().unwrap();
            let mut queue = core.slot_queue.lock().unwrap();
            if active.contains(job_id) { true } else {
                if !queue.iter().any(|id| id == job_id) { queue.push_back(job_id.to_string()); }
                // Görevi bitmiş (iptal izi kalmamış) bekleyen sırayı tıkamasın.
                let running = core.cancels.lock().unwrap();
                queue.retain(|id| id == job_id || running.contains_key(id));
                drop(running);
                if active.is_empty() && queue.front().map(String::as_str) == Some(job_id) {
                    queue.pop_front();
                    active.insert(job_id.to_string());
                    true
                } else { false }
            }
        };
        if taken { return Ok(()); }
        sleep(Duration::from_secs(2)).await;
    }
}

fn release_slot(core: &Core, job_id: &str) { core.active.lock().unwrap().remove(job_id); }

/// `wait_for` listesindeki her işin MR'ı birleşene kadar slot almadan bekler. Bağımlı iş daha başlamadıysa da bekler.
async fn wait_for_dependencies(app: &AppHandle, core: &Arc<Core>, job_id: &str, cancel: &AtomicBool) -> Result<(), String> {
    let mut announced = String::new();
    loop {
        check_cancel(cancel)?;
        let deps = job_copy(core, job_id).map(|j| j.wait_for).unwrap_or_default();
        if deps.is_empty() { return Ok(()); }
        let config = core.config.lock().unwrap().clone();
        let mut pending = Vec::new();
        for dep in &deps {
            let iid = core.jobs.lock().unwrap().iter().find(|j| &j.issue_id == dep).and_then(|j| j.mr_iid);
            let merged = match (iid, core.host(&config)) {
                (Some(iid), Ok(host)) => host.change(iid).await
                    .map(|mr| mr.state == CrState::Merged).unwrap_or(false),
                _ => false,
            };
            if !merged { pending.push(dep.clone()); }
        }
        if pending.is_empty() {
            with_job(core, job_id, |j| { j.logs.push(format!("Beklenen işler birleşti ({}); iş başlıyor.", j.wait_for.join(", "))); j.wait_for.clear(); });
            return Ok(());
        }
        let message = format!("{} birleşmesi bekleniyor (aynı dosyalar)", pending.join(", "));
        if message != announced { update_job(app, core, job_id, "queued", message.clone()); announced = message; }
        for _ in 0..30 { check_cancel(cancel)?; sleep(Duration::from_secs(2)).await; }
    }
}

async fn run_queued(app: AppHandle, core: Arc<Core>, job_id: String, start: Phase) {
    // `retry_job_inner` iptal izini önceden koymuş olabilir (sıra korunsun diye); aynısı kullanılır, arada verilen dur komutu kaybolmaz.
    let cancel = core.cancels.lock().unwrap().entry(job_id.clone()).or_insert_with(|| Arc::new(AtomicBool::new(false))).clone();
    if let Err(_) = wait_for_dependencies(&app, &core, &job_id, &cancel).await {
        update_job(&app, &core, &job_id, "stopped", "Kuyruktayken durduruldu");
        core.cancels.lock().unwrap().remove(&job_id);
        return;
    }
    let needs_slot = rules::phase_needs_slot(start);
    if needs_slot {
        if let Err(_) = acquire_slot(&core, &job_id, &cancel).await {
            update_job(&app, &core, &job_id, "stopped", "Kuyruktayken durduruldu");
            core.cancels.lock().unwrap().remove(&job_id);
            return;
        }
    }
    let mut waiting = false;
    if let Err(error) = run_workflow(&app, &core, &job_id, start, &cancel).await {
        // Her durma yolu (zaman aşımı, MR kapandı, iptal, sınır beklemesi) okuma hatası sayacını sıfırlar.
        reset_ci_read_failures(&core, &job_id);
        let status = if cancel.load(Ordering::SeqCst) { "stopped" } else { "needs_attention" };
        let (reason, message) = split_reason(&error);
        if status == "needs_attention" && reason == stop_reason::ERROR && rules::is_usage_limit_error(&error) {
            // Kullanım sınırı müdahale istemez: iş sıfırlanma saatine kadar bekler, sonra kendiliğinden sürer (açılışta da).
            let config = core.config.lock().unwrap().clone();
            let codex_until = core.codex_limited_until.lock().unwrap().clone();
            let owner = agent::limit_owner(&config, &error, codex_until.as_deref(), Utc::now());
            let at = rules::usage_limit_retry_at(&error, chrono::Local::now().fixed_offset());
            // İkisi de doluysa hangisi önce kalkarsa o an denenir (Codex kalkınca aşamalar yine Codex'e gider).
            let at = codex_until.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .filter(|c| owner == "Codex ve Claude" && *c < at && *c > chrono::Local::now().fixed_offset()).unwrap_or(at);
            let when = at.format("%d.%m %H:%M").to_string();
            with_job(&core, &job_id, |job| {
                job.status = WAITING_LIMIT.into();
                job.stop_reason = Some(stop_reason::USAGE_LIMIT.into());
                job.retry_at = Some(at.to_rfc3339());
                job.message = format!("{} kullanım sınırı doldu; {} itibarıyla kendiliğinden yeniden denenecek.", owner, when);
                job.logs.push(format!("{} kullanım sınırı: {} · yeniden deneme {}", owner, tail_chars(&agent::strip_limit_tag(&message), 200), when));
                job.advice = None; job.advice_chat.clear();
            });
            waiting = true;
        } else if status == "needs_attention" && reason == stop_reason::BASE_BROKEN {
            // Taban kırık müdahale istemez: iş bekler, taban o job'larda yeşile dönünce nöbet tabanı eşitleyip sürdürür.
            with_job(&core, &job_id, |job| {
                job.status = BASE_BROKEN.into();
                job.stop_reason = Some(stop_reason::BASE_BROKEN.into());
                job.resume_phase = Some(Phase::SyncBase.as_str().into());
                job.message = message.clone();
                job.logs.push(format!("Taban kırık beklemesi: {}", message));
                job.advice = None; job.advice_chat.clear();
            });
        } else {
        with_job(&core, &job_id, |job| {
            job.status = status.into();
            job.message = message.clone();
            job.stop_reason = Some(if status == "stopped" { "stopped".into() } else { reason.clone() });
            if status == "needs_attention" { job.metrics.needs_attention += 1; }
            job.advice = None; job.advice_chat.clear();
        });
        write_metrics(&core, &job_id, status);
        publish(&app, &core);
        if status == "needs_attention" && reason != stop_reason::UNVERIFIED_CHECKS {
            tauri::async_runtime::spawn(generate_advice(app.clone(), core.clone(), job_id.clone()));
        }
        }
    }
    core.cancels.lock().unwrap().remove(&job_id);
    release_slot(&core, &job_id);
    // Sınır beklemesinde yarıda kalan turun sebebi (ör. düzeltme turu) korunur; yeniden denemede aynı istem verilir.
    if !waiting { core.pending_fix.lock().unwrap().remove(&job_id); }
    core.infra_retried.lock().unwrap().retain(|key| key != &job_id && key != &format!("{}#claude", job_id));
    core.resynced.lock().unwrap().remove(&job_id);
    publish(&app, &core);
}

/// Hata metni `reason:: mesaj` biçimindeyse sebebi ayırır.
fn split_reason(error: &str) -> (String, String) {
    match error.split_once(":: ") {
        Some((reason, message)) if !reason.contains(' ') && reason.len() < 40 => (reason.to_string(), message.to_string()),
        _ => (stop_reason::ERROR.to_string(), error.to_string()),
    }
}

fn stop(reason: &str, message: impl Into<String>) -> String { format!("{}:: {}", reason, message.into()) }

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) { Err("Kullanıcı tarafından durduruldu.".into()) } else { Ok(()) }
}

// ── Git ───────────────────────────────────────────────────────────────────

async fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_env(cwd, args, &[]).await
}

/// Slipway'in kendi fetch'leri sırayla koşar (işler aynı klonu paylaşır); dışarıdan (Claude) gelen yarışa karşı da
/// kilit hatası birkaç kez yeniden denenir.
static FETCH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn git_env(cwd: &Path, args: &[&str], env: &[(String, String)]) -> Result<String, String> {
    if args.first() != Some(&"fetch") { return git_once(cwd, args, env).await; }
    let _guard = FETCH_LOCK.lock().await;
    let mut attempt = 0;
    loop {
        match git_once(cwd, args, env).await {
            Err(error) if attempt < 3 && is_ref_lock_race(&error) => { attempt += 1; sleep(Duration::from_secs(2 * attempt)).await; }
            result => return result,
        }
    }
}

async fn git_once(cwd: &Path, args: &[&str], env: &[(String, String)]) -> Result<String, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd).args(args).env("GIT_TERMINAL_PROMPT", "0").env("GIT_EDITOR", "true");
    for (key, value) in env { command.env(key, value); }
    let output = timeout(Duration::from_secs(300), command.output()).await
        .map_err(|_| "Git işlemi zaman aşımına uğradı.".to_string())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("git {}: {}", args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).chars().take(600).collect::<String>().trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn author_env(config: &Config) -> Vec<(String, String)> {
    vec![
        ("GIT_AUTHOR_NAME".into(), config.workspace.author_name.clone()),
        ("GIT_AUTHOR_EMAIL".into(), config.workspace.author_email.clone()),
        ("GIT_COMMITTER_NAME".into(), config.workspace.author_name.clone()),
        ("GIT_COMMITTER_EMAIL".into(), config.workspace.author_email.clone()),
    ]
}

async fn git_commit(cwd: &Path, message: &str, config: &Config) -> Result<(), String> {
    git_env(cwd, &["commit", "--no-verify", "-m", message], &author_env(config)).await
        .map(|_| ()).map_err(|e| format!("Git commit başarısız: {}", e))
}

async fn git_ok(cwd: &Path, args: &[&str]) -> bool { git(cwd, args).await.is_ok() }

// ── YouTrack yazmaları (yumuşak hata) ─────────────────────────────────────

async fn tracker_set_state(core: &Core, config: &Config, issue_id: &str, state: &str) -> Result<(), String> {
    core.tracker(config)?.set_state(issue_id, state).await.map_err(Into::into)
}

async fn tracker_comment(core: &Core, config: &Config, issue_id: &str, text: &str) -> Result<(), String> {
    core.tracker(config)?.comment(issue_id, text).await.map_err(Into::into)
}

fn fail_soft(app: &AppHandle, core: &Core, job_id: &str, what: &str, result: Result<(), String>) {
    match result {
        Ok(()) => append_log(app, core, job_id, format!("{} tamam.", what)),
        Err(error) => append_log(app, core, job_id, format!("{} yapılamadı (devam ediliyor): {}", what, error)),
    }
}

// ── İş akışı ──────────────────────────────────────────────────────────────

/// Açılışta `--retry` ilk YouTrack eşitlemesinden önce koşar; iş kaydının metni gerekiyorsa eşitleme en çok 60 sn beklenir.
async fn loaded_issue(core: &Core, job: &Job, config: &Config, issue: &Issue) -> Issue {
    if !issue.description.is_empty() { return issue.clone(); }
    for _ in 0..30 {
        if let Some(found) = core.issues.lock().unwrap().iter().find(|i| i.id == job.issue_id).cloned() { return found; }
        sleep(Duration::from_secs(2)).await;
    }
    issue_for_job(core, job, config)
}

fn issue_for_job(core: &Core, job: &Job, config: &Config) -> Issue {
    core.issues.lock().unwrap().iter().find(|issue| issue.id == job.issue_id).cloned().unwrap_or_else(|| Issue {
        id: job.issue_id.clone(), summary: job.title.clone(), description: String::new(), project: config.tracker.project.clone(),
        kind: if job.branch.starts_with(&format!("{}/", config.profile().branch.bug_prefix)) { config.profile().branch.bug_type.clone() } else { "Feature".into() }, state: String::new(),
        url: providers::issue_url(config, &job.issue_id), updated: 0, mr_url: job.mr_url.clone(), mr_state: None, mr_iid: job.mr_iid, mr_pipeline: job.ci_status.clone(), mr_merge_status: None, mr_primary: false, comments: Vec::new(),
        open_dependencies: Vec::new(), auto_start_block: None,
    })
}

fn set_phase(app: &AppHandle, core: &Core, job_id: &str, phase: Phase) {
    with_job(core, job_id, |job| job.resume_phase = Some(phase.as_str().into()));
    publish(app, core);
}

fn queue_fix(core: &Core, job_id: &str, config: &Config, kind: FixKind) -> Result<(), String> {
    // Karar numarası çakışması başka işin birleşmesinden doğar ve yalnız yeniden adlandırmadır; düzeltme hakkını
    // yemez (aksi hâlde başka dalın birleşmesi yüzünden iş "hak bitti" ile durabilir).
    if matches!(kind, FixKind::Decision(..)) {
        core.pending_fix.lock().unwrap().insert(job_id.to_string(), kind);
        return Ok(());
    }
    let round = with_job(core, job_id, |job| { job.fix_round += 1; job.fix_round }).unwrap_or(0);
    if round > config.flow.max_fix_rounds {
        let reason = match &kind {
            FixKind::Unlisted(..) => stop_reason::UNLISTED_CHANGES,
            FixKind::Conflict(..) => stop_reason::MERGE_CONFLICT,
            FixKind::Completeness(..) => stop_reason::INCOMPLETE,
            _ => stop_reason::MAX_FIX_ROUNDS,
        };
        let gaps: &[String] = match &kind { FixKind::Completeness(problems) => problems, _ => &[] };
        return Err(stop(reason, rules::fix_rounds_exhausted_message(round - 1, config.flow.max_fix_rounds, gaps)));
    }
    core.pending_fix.lock().unwrap().insert(job_id.to_string(), kind);
    Ok(())
}

async fn run_workflow(app: &AppHandle, core: &Core, job_id: &str, start: Phase, cancel: &AtomicBool) -> Result<(), String> {
    let config = core.config.lock().unwrap().clone();
    // Depodan gelen profilin betikleri ve yasakları onaylanmadan hiçbir aşama koşmaz.
    if let Some(pending) = pending_profile_approval(core, &config) { return Err(profile_approval_error(&pending)); }
    let mut phase = start;
    let mut guard = rules::LoopGuard::default();
    // Bir önceki adım "pipeline yeniden koşuyor ya da yeşil, izlemeye dön" geçişiydi: bu giriş döngü bekçisine sayılmaz.
    let mut rewatch = false;
    // CI düzeltmesi slot alındıktan sonra güncel pipeline, job listesi ve loglarla doğrulandı.
    let mut ci_fix_fresh = false;
    loop {
        // Slot adım başına: ağır adıma (kod, kontrol, inceleme) geri dönülürse beklenir, hafif adımlarda bırakılır.
        if rules::phase_needs_slot(phase) {
            if !core.active.lock().unwrap().contains(job_id) {
                append_log(app, core, job_id, format!("{} için iş slotu bekleniyor", phase.as_str()));
                acquire_slot(core, job_id, cancel).await?;
            }
        } else { release_slot(core, job_id); }
        set_phase(app, core, job_id, phase);
        check_cancel(cancel)?;
        let job = job_copy(core, job_id).ok_or("Çalışma kaydı kayboldu.")?;
        let issue = issue_for_job(core, &job, &config);
        let worktree = PathBuf::from(&job.worktree);
        // Eksiksizlik turu yalnız raporu düzeltip ağacı değiştirmeyebilir; bu tur `max_fix_rounds` ile zaten sınırlı.
        // Bekçiye sayılırsa `max_fix_rounds` 3'ün üstündeyken iş `incomplete` yerine `loop_detected` ile durur ve eksikler kaybolur.
        let completeness_round = phase == Phase::Code
            && matches!(core.pending_fix.lock().unwrap().get(job_id), Some(FixKind::Completeness(_)));
        let counted = rules::loop_guard_counts(phase, completeness_round, std::mem::take(&mut rewatch));
        if counted && worktree.exists() {
            let tree = worktree_tree(&worktree).await;
            let head = git(&worktree, &["rev-parse", "HEAD"]).await.unwrap_or_default();
            let visits = guard.visit(phase, tree.as_deref(), &head);
            if visits >= rules::LOOP_LIMIT {
                return Err(stop(stop_reason::LOOP_DETECTED, format!(
                    "Döngü bekçisi: {} aşamasına kod değişmeden {}. kez gelindi; akış durduruldu. Günlükteki son adımlara bakıp \"Claude'a geri gönder\" ya da \"Kaldığı yerden devam et\" seçin.",
                    phase.as_str(), visits)));
            }
        }
        phase = match phase {
            Phase::Prepare => { prepare(app, core, job_id, &issue, &config, cancel).await?; Phase::Code }
            Phase::Code => 'code: {
                // CI düzeltme turu yerel Docker istemez: Colima arızası CI düzeltmesini durdurmasın. Ön kontrol az önce
                // (Claude ortam engeli yolunda) koştuysa tekrarlanmaz. İşaret saklı tur atılsa da burada tüketilir; yoksa
                // izlemeden sonraki CI dışı kod turu ön kontrolü bir kez atlardı.
                let fresh = core.preflight_fresh.lock().unwrap().remove(job_id);
                // Saklı CI düzeltmesi (ortam onarımı, sınır beklemesi, yeniden deneme) Claude'a gitmeden güncel pipeline okunur.
                if !std::mem::take(&mut ci_fix_fresh) && stored_ci_fix_stale(app, core, job_id, &job, &config, &worktree).await? {
                    rewatch = true;
                    break 'code Phase::WatchCi;
                }
                let (ci_round, resuming) = match core.pending_fix.lock().unwrap().get(job_id) {
                    Some(FixKind::Ci(..)) => (true, false),
                    Some(FixKind::Resume(_)) => (false, true),
                    _ => (false, false),
                };
                if let Some(FixKind::Checks(summary, _)) = core.pending_fix.lock().unwrap().get(job_id) {
                    require_verified_checks(&config, Some(summary), &job.unverified_accepted, CheckGate::Fix)?;
                }
                // Turun türü kalıcı kaydedilir; "kaldığın yerden devam" sürdürdüğü turun türünü korur.
                if !resuming { with_job(core, job_id, |job| job.ci_fix_open = Some(ci_round)); }
                if worktree.exists() && !fresh && !ci_round { preflight(app, core, job_id, &config, &worktree, cancel).await?; }
                code_round(app, core, job_id, &issue, &config, &worktree, cancel).await?
            }
            Phase::LocalChecks => {
                let tree = worktree_tree(&worktree).await;
                if tree.is_some() && (tree == job.checks_tree || tree == job.unverified_tree) {
                    require_verified_checks(&config, job.checks.as_ref(), &job.unverified_accepted, CheckGate::Fix)?;
                }
                // Açık istisnayla kabul edilmiş kontrol aynı ağaçta yeniden koşmaz.
                let passed = job.checks.as_ref().map(|c| c.ok).unwrap_or(false) || (config.flow.allow_unverified_unchanged_tree
                    && !job.unverified_accepted.is_empty() && !job.checks.as_ref().is_some_and(|c| c.failed_tests.iter().any(is_uncertain_timing)));
                let notes = format!("{}\n{}", job.claude_notes, job.report.as_ref().map(|r| r.mr.notes.as_str()).unwrap_or(""));
                // Yalnız doğrulanamayan testler için açılan Claude turu koda dokunmadıysa tam kontrol (en az 120 dk) aynı
                // sonucu verirdi: eldeki özetle bir kez geçilir.
                let unchanged_repeat = if tree.is_some() && tree == job.unverified_tree {
                    job.checks.as_ref().and_then(|c| rules::unverified_only_repeat_profile(config.profile(), config.flow.allow_unverified_unchanged_tree, &job.unverified_sent, c, false, &notes))
                } else { None };
                if tree.is_some() && tree == job.checks_tree && passed {
                    // Yalnız rapor listesi düzeltilen turdan sonra 20 dk'lık kontrol aynı ağaçta tekrar koşuyordu.
                    append_log(app, core, job_id, "Çalışma ağacı son geçen kontrolden beri değişmedi; yerel kontroller atlandı.".into());
                    after_checks_logged(app, core, job_id, &config, &job)
                } else if let Some(keys) = unchanged_repeat {
                    append_log(app, core, job_id, "Claude doğrulanamayan testler için koda dokunmadı; aynı ağaçta kontroller yeniden koşulmadı.".into());
                    accept_unverified(app, core, job_id, tree.clone(), keys);
                    after_checks_logged(app, core, job_id, &config, &job)
                } else {
                preflight(app, core, job_id, &config, &worktree, cancel).await?;
                let mut outcome = local_checks(app, core, job_id, &job, &config, &worktree, cancel).await?;
                // Altyapı adımı düştü (compose-up, role-setup, 137): Claude'a gitmez. Ön kontrol onarır, kontroller bir kez yinelenir.
                if let CheckOutcome::Infra(message) = &outcome {
                    if core.infra_retried.lock().unwrap().insert(job_id.to_string()) {
                        append_log(app, core, job_id, format!("Kontrol altyapısı düştü ({}); ortam onarılıp kontroller bir kez yinelenecek.", tail_chars(message, 300)));
                        preflight(app, core, job_id, &config, &worktree, cancel).await?;
                        outcome = local_checks(app, core, job_id, &job, &config, &worktree, cancel).await?;
                    }
                }
                match outcome {
                CheckOutcome::Pass => {
                    core.infra_retried.lock().unwrap().remove(job_id);
                    with_job(core, job_id, |job| { job.checks_tree = tree.clone(); job.unverified_sent.clear(); job.unverified_accepted.clear(); });
                    after_checks_logged(app, core, job_id, &config, &job)
                }
                CheckOutcome::Related(list) => {
                    let summary = job_copy(core, job_id).and_then(|j| j.checks).unwrap_or_default();
                    require_verified_checks(&config, Some(&summary), &[], CheckGate::Fix)?;
                    let tree_changed = tree.is_none() || tree != job.unverified_tree;
                    if let Some(keys) = rules::unverified_only_repeat_profile(config.profile(), config.flow.allow_unverified_unchanged_tree, &job.unverified_sent, &summary, tree_changed, &notes) {
                        core.infra_retried.lock().unwrap().remove(job_id);
                        accept_unverified(app, core, job_id, tree.clone(), keys);
                        after_checks_logged(app, core, job_id, &config, &job)
                    } else {
                        // Tur yalnız doğrulanamayan testler yüzünden açılıyorsa hangileri olduğu saklanır (tek seferlik geçiş).
                        let sent: Vec<String> = rules::baseline_verification_targets_profile(config.profile(), &summary).iter().map(rules::failed_test_key).collect();
                        with_job(core, job_id, |job| { job.unverified_sent = sent; job.unverified_tree = tree.clone(); job.unverified_accepted.clear(); });
                        queue_fix(core, job_id, &config, FixKind::Checks(summary, list))?;
                        Phase::Code
                    }
                }
                CheckOutcome::UserReview(message) => return Err(stop(stop_reason::UNVERIFIED_CHECKS, message)),
                CheckOutcome::Infra(message) => return Err(stop(stop_reason::INFRA_ERROR, message)),
            } }
            },
            Phase::Bench => {
                let tree = worktree_tree(&worktree).await;
                // Taban geride kaldıysa ölçüm burada koşulmaz: SyncBase birleştirince ağaç değişir ve ölçüm son hâlde yeniden
                // gerekirdi (bir işte iki kez ~1,5 sa ölçüldü). Birleştirme sonrası denetimde (resynced) koşar.
                let _ = git(&worktree, &["fetch", "--quiet", "origin", &job.base_branch]).await;
                let behind = !git_ok(&worktree, &["merge-base", "--is-ancestor", &format!("origin/{}", job.base_branch), "HEAD"]).await;
                if !config.benchmark_enabled() {
                    // Ölçüm ayarlardan kapatıldıysa bu aşamadan sürdürülen iş de ölçmez (kredi bitince
                    // Bench'te duran iş yeniden denemede yine ölçecekti).
                    append_log(app, core, job_id, "Ayarlarda benchmark ölçümü kapalı; ölçüm atlandı.".into());
                    Phase::Review
                } else if bench_waived_profile(config.profile(), &loaded_issue(core, &job, &config, &issue).await) {
                    // İş kaydı ölçümü açıkça dışarıda bırakıyorsa (ör. "Benchmark gerekmez") yol tabanlı kural uygulanmaz.
                    append_log(app, core, job_id, "İş kaydı benchmark gerekmediğini söylüyor; ölçüm koşulmadı.".into());
                    Phase::Review
                } else if behind && !core.resynced.lock().unwrap().contains(job_id) {
                    append_log(app, core, job_id, "Taban dal ilerlemiş; benchmark ölçümü taban eşitlemesinden sonra son hâlde koşacak.".into());
                    Phase::Review
                } else if tree.is_some() && job.bench.as_ref().is_some_and(|b| b.tree == tree && bench_verdict(b.rc) != BenchVerdict::Infra) {
                    append_log(app, core, job_id, "Çalışma ağacı son benchmark ölçümünden beri değişmedi; ölçüm tekrarlanmadı.".into());
                    Phase::Review
                } else if let Some(changed) = bench_reusable_after(config.profile(), &worktree, job.bench.as_ref(), tree.as_deref()).await {
                    // Yalnız belge/arayüz/test değiştiyse (ör. yalnız karar kaydının numarası değişti) ~45 dk'lık ölçüm tekrarlanmaz.
                    append_log(app, core, job_id, format!("Son ölçümden beri yalnız ölçümü etkilemeyen dosyalar değişti ({}); önceki benchmark sonucu kullanılıyor.",
                        changed.iter().take(5).cloned().collect::<Vec<_>>().join(", ")));
                    with_job(core, job_id, |j| if let Some(b) = j.bench.as_mut() { b.tree = tree.clone(); });
                    Phase::Review
                } else {
                    let result = bench_phase(app, core, job_id, &job, &config, &worktree, tree, cancel).await?;
                    match bench_verdict(result.rc) {
                        BenchVerdict::Pass => Phase::Review,
                        BenchVerdict::Regression if !job.bench_fix_used => {
                            with_job(core, job_id, |j| j.bench_fix_used = true);
                            queue_fix(core, job_id, &config, FixKind::Bench(result.summary.clone()))?;
                            Phase::Code
                        }
                        BenchVerdict::Regression => {
                            append_log(app, core, job_id, "Benchmark gerilemesi düzeltme turundan sonra da sürüyor; onay ekranına ve MR'a not düşülecek.".into());
                            Phase::Review
                        }
                        BenchVerdict::Infra => return Err(stop(stop_reason::INFRA_ERROR,
                            format!("Benchmark ölçümü koşulamadı (çıkış {}). Log: {}", result.rc, result.after_dir))),
                    }
                }
            },
            Phase::Review => if job.acknowledged.iter().any(|a| a == stop_reason::MAX_REVIEW_ROUNDS) {
                // Kullanıcı kalan eksikleri kabul etti ("Onayla ve devam et"); bir kez geçerli, MR notuna yazılır.
                append_log(app, core, job_id, "Kullanıcı inceleme eksiklerini kabul etti; inceleme atlandı, eksikler MR notuna yazıldı.".into());
                let missing = job.logs.iter().rev().find_map(|l| l.strip_prefix("İnceleme eksik buldu: ")).unwrap_or("ayrıntı günlükte").to_string();
                with_job(core, job_id, |job| {
                    job.review_complete = false;
                    job.acknowledged.retain(|a| a != stop_reason::MAX_REVIEW_ROUNDS);
                    if let Some(r) = job.report.as_mut() { r.mr.notes.push_str(&format!("\n- Kullanıcı onayıyla kabul edilen inceleme eksiği: {}", missing)); }
                });
                Phase::Stage
            } else if core.resynced.lock().unwrap().remove(job_id) {
                append_log(app, core, job_id, "Taban güncellemesi sonrası inceleme tekrarlanmadı (kod değişmedi).".into());
                Phase::Stage
            } else if job.reviewed_tree.is_some() && worktree_tree(&worktree).await == job.reviewed_tree {
                // Yalnız rapor listesi düzeltildi, kod aynı; eksiksiz bulunan ağaç yeniden incelenmez (tur 3/2 açılıyordu).
                append_log(app, core, job_id, "Çalışma ağacı eksiksiz bulunan incelemeden beri değişmedi; inceleme tekrarlanmadı.".into());
                Phase::Stage
            } else { let tree = worktree_tree(&worktree).await; match review(app, core, job_id, &issue, &job, &config, &worktree, cancel).await? {
                None => { with_job(core, job_id, |job| job.reviewed_tree = tree.clone()); Phase::Stage }
                Some(verdict) => { queue_fix(core, job_id, &config, FixKind::Review(verdict))?; Phase::Code }
            } },
            Phase::Stage => match stage(app, core, job_id, &job, &config, &worktree).await? {
                StageOutcome::Staged => Phase::Commit,
                StageOutcome::NothingNew => Phase::SyncBase,
                StageOutcome::Unlisted(unlisted, missing) => { queue_fix(core, job_id, &config, FixKind::Unlisted(unlisted, missing))?; Phase::Code }
                StageOutcome::MigrationClash(clashes, next) => { queue_fix(core, job_id, &config, FixKind::Migration(clashes, next))?; Phase::Code }
                StageOutcome::DecisionClash(clashes, next) => { queue_fix(core, job_id, &config, FixKind::Decision(clashes, next))?; Phase::Code }
            },
            Phase::Commit => { commit(app, core, job_id, &issue, &job, &config, &worktree).await?; Phase::SyncBase }
            Phase::SyncBase => {
                let before = git(&worktree, &["rev-parse", "HEAD"]).await.unwrap_or_default();
                match sync_base(app, core, job_id, &job, &config, &worktree).await? {
                    None => {
                        let after = git(&worktree, &["rev-parse", "HEAD"]).await.unwrap_or_default();
                        // Push'a yalnız kontrolden geçmiş ağaç gider. HEAD'in bu turda değişip değişmediği yetmez: kontrol
                        // slotu beklenirken uygulama kapanırsa iş SyncBase'den sürer, birleştirme zaten yapılmış görünür
                        // ve denetlenmemiş ağaç onaya gidiyordu.
                        let tree = worktree_tree(&worktree).await;
                        let recheck = match &tree {
                            // Ölçüm ertelendiyse (taban gerideydi) ya da ölçülen ağaç bu değilse de denetim yeniden koşar.
                            Some(_) => after != before || tree != job.checks_tree
                                || (after_checks(&config, &job) == Phase::Bench && !bench_waived_profile(config.profile(), &issue) && job.bench.as_ref().map(|b| &b.tree) != Some(&tree)),
                            None => after != before && !core.resynced.lock().unwrap().contains(job_id),
                        };
                        if recheck {
                            // HEAD değişmediyse taban alınmamıştır (güncel ya da MR yeşil ve çakışmasız); kontrol edilen ağaç son hâl değil.
                            append_log(app, core, job_id, if after != before { "Taban dal ilerlemişti; güncel tabanda kontroller tekrar koşacak.".into() }
                                else { "Taban alınmadı; kontrol edilen ağaç son hâl olmadığı için kontroller tekrar koşacak.".to_string() });
                            core.resynced.lock().unwrap().insert(job_id.to_string());
                            Phase::LocalChecks
                        } else { Phase::Push }
                    }
                    Some(files) => { queue_fix(core, job_id, &config, FixKind::Conflict(files))?; Phase::Code }
                }
            }
            Phase::Push => 'push: {
                require_verified_checks(&config, job.checks.as_ref(), &job.unverified_accepted, CheckGate::Push)?;
                // Onay beklerken saatler geçebilir: uzak dal ve karar numarası push'tan hemen önce yeniden denetlenir.
                match adopt_remote_branch(app, core, job_id, &job, &config, &worktree, "Push öncesi").await? {
                    Adopted::Nothing => {}
                    // Yerelin her commit'i uzakta var: gönderilecek bir şey yok, MR'ın güncel pipeline'ı izlenir.
                    Adopted::FastForwarded => {
                        append_log(app, core, job_id, "Uzak dal yereli kapsıyor; push gerekmedi, MR'ın güncel başı izlenecek.".into());
                        break 'push if job.mr_iid.is_some() { Phase::WatchCi } else { Phase::CreateMr };
                    }
                    Adopted::Merged => {
                        append_log(app, core, job_id, "Uzak dalla birleşmiş ağaçta kontroller tekrar koşacak.".into());
                        core.resynced.lock().unwrap().insert(job_id.to_string());
                        break 'push Phase::LocalChecks;
                    }
                }
                // Karar numarası iş sürerken başka dalda alınabilir (ya da iki dalda aynı numara alınabilir).
                if let Some((clashes, next)) = decision_clash(config.profile(), app, core, job_id, &job, &worktree).await {
                    queue_fix(core, job_id, &config, FixKind::Decision(clashes, next))?;
                    break 'push Phase::Code;
                }
                let auto_approved = config.flow.require_mr_approval && config.flow.auto_approve && !job.acknowledged.iter().any(|a| a == stop_reason::MR_APPROVAL)
                    && auto_approve(app, core, job_id, &config, &worktree).await;
                if config.flow.require_mr_approval && !auto_approved && !job.acknowledged.iter().any(|a| a == stop_reason::MR_APPROVAL) {
                    let title = commit_title_for(config.profile(), &job, &issue);
                    let files = job.report.as_ref().map(|r| r.files.len()).unwrap_or(0);
                    with_job(core, job_id, |job| {
                        job.stop_reason = None;
                        if job.metrics.awaiting_since.is_none() { job.metrics.awaiting_since = Some(Utc::now().to_rfc3339()); }
                    });
                    update_job(app, core, job_id, "awaiting_approval", format!(
                        "Push ve {} için onay bekleniyor · {} · {} dosya, {} satır · hedef {}",
                        if job.mr_iid.is_some() { "MR güncellemesi" } else { "MR açma" }, title, files, job.diff_lines, job.base_branch));
                    append_log(app, core, job_id, "Onay bekleniyor: worktree'deki commit'i inceleyip \"Push ve MR'ı gönder\" ile devam edin.".into());
                    return Ok(());
                }
                push(app, core, job_id, &job, &worktree).await?;
                with_job(core, job_id, |job| job.acknowledged.retain(|a| a != stop_reason::MR_APPROVAL));
                if job.mr_iid.is_some() { Phase::WatchCi } else { Phase::CreateMr }
            }
            Phase::CreateMr => { create_mr(app, core, job_id, &issue, &config).await?; Phase::WatchCi }
            Phase::WatchCi => 'watch: {
                release_slot(core, job_id);
                // Güncel CI okuması az önce geçici hatayla bitti: izleyici aynı düşük pipeline'ı hemen yeniden verip
                // ardışık hata hakkını saniyeler içinde tüketmesin diye slotsuz kısa bir bekleme.
                if job.ci_read_failures > 0 {
                    for _ in 0..120 { if cancel.load(Ordering::SeqCst) { break; } sleep(Duration::from_millis(250)).await; }
                    check_cancel(cancel)?;
                }
                // Başkası dala push ettiyse yerel worktree önce uzak uca getirilir; izlenen commit MR'ın güncel başı olur.
                if adopt_remote_branch(app, core, job_id, &job, &config, &worktree, "Pipeline izlemesi").await? == Adopted::Merged {
                    core.resynced.lock().unwrap().insert(job_id.to_string());
                    break 'watch Phase::LocalChecks;
                }
                let outcome = watch_pipeline(app, core, job_id, &job, &config, &worktree, cancel).await;
                // Pipeline düzeltilecek düşüş olmaktan çıktıysa önceki okuma hataları sonraki düşüşe taşınmaz.
                if matches!(outcome, Ok(None)) { reset_ci_read_failures(core, job_id); }
                match outcome? {
                    None => match mr_conflict_after_green(core, &config, &job).await {
                        false => Phase::Done,
                        true => {
                            acquire_slot(core, job_id, cancel).await?;
                            with_job(core, job_id, reset_rounds_for_conflict);
                            append_log(app, core, job_id, "MR taban dalla çakışıyor; taban eşitlemesine dönülüyor.".into());
                            Phase::SyncBase
                        }
                    },
                    Some((pipeline, _traces)) => {
                        // Düzeltme turu yalnız güncel uçta: izleme sürerken başkası push ettiyse eski pipeline düzeltilmez.
                        match adopt_remote_branch(app, core, job_id, &job, &config, &worktree, "CI düzeltmesi öncesi").await? {
                            Adopted::Nothing => {}
                            Adopted::FastForwarded => {
                                append_log(app, core, job_id, format!("Pipeline #{} eski uca aitti; CI düzeltmesi açılmadı, güncel baş izleniyor.", pipeline.id));
                                break 'watch Phase::WatchCi;
                            }
                            Adopted::Merged => {
                                core.resynced.lock().unwrap().insert(job_id.to_string());
                                break 'watch Phase::LocalChecks;
                            }
                        }
                        acquire_slot(core, job_id, cancel).await?;
                        // Slot beklenirken MR başı değişmiş, pipeline yeniden koşturulmuş, yeşillenmiş ya da iptal edilmiş olabilir.
                        let read = latest_mr_pipeline(core, &config, &job, &worktree).await;
                        let latest = read.as_ref().ok().and_then(|(_, latest)| latest.clone());
                        let refreshed = match read {
                            Ok((mr_head, _)) => read_ci_fix(core, &config, &pipeline, mr_head.as_deref(), latest.as_ref()).await,
                            Err(error) => Err(error),
                        };
                        let (pipeline, traces) = match refreshed {
                            Ok(CiFixRefresh::Ready(fresh, traces)) => { note_ci_read(core, job_id, None)?; (fresh, traces) }
                            Ok(CiFixRefresh::Rewatch(decision)) => {
                                note_ci_read(core, job_id, None)?;
                                release_slot(core, job_id);
                                append_log(app, core, job_id, format!("Pipeline #{} için CI düzeltmesi açılmadı ({}); izlemeye dönüldü.",
                                    pipeline.id, ci_refresh_rewatch_reason(decision, latest.as_ref())));
                                rewatch = true;
                                break 'watch Phase::WatchCi;
                            }
                            // Okuma hatası eski job/log ile tur açmaz. Geçici hata izlemeye döner; sınırda ya da yetki
                            // reddinde iş durur.
                            Err(error) => {
                                let count = note_ci_read(core, job_id, Some(&error))?.unwrap_or(0);
                                release_slot(core, job_id);
                                append_log(app, core, job_id, format!("Pipeline #{} için güncel CI verisi okunamadı ({}); eski job/log bilgisiyle düzeltme turu açılmadı, izlemeye dönüldü (ardışık okuma hatası {}/{}).",
                                    pipeline.id, error.message, count, rules::CI_READ_FAILURE_LIMIT));
                                rewatch = true;
                                break 'watch Phase::WatchCi;
                            }
                        };
                        with_job(core, job_id, |job| job.pipeline = Some(pipeline.clone()));
                        let round = with_job(core, job_id, |job| { job.ci_round += 1; job.ci_round }).unwrap_or(0);
                        if round > config.flow.max_ci_rounds {
                            return Err(stop(stop_reason::MAX_CI_ROUNDS, format!("CI düzeltme hakkı bitti ({}). Pipeline: {}", config.flow.max_ci_rounds, pipeline.web_url)));
                        }
                        core.pending_fix.lock().unwrap().insert(job_id.to_string(), FixKind::Ci(pipeline, traces));
                        // Pipeline, düşen job listesi, altyapı sınıflandırması ve loglar slot sonrasında yenilendi.
                        ci_fix_fresh = true;
                        Phase::Code
                    }
                }
            }
            Phase::Done => {
                let mr = job.mr_url.clone().unwrap_or_default();
                with_job(core, job_id, |job| job.stop_reason = None);
                update_job(app, core, job_id, "done", format!("Tamamlandı. MR: {}", mr));
                write_metrics(core, job_id, "done");
                return Ok(());
            }
        };
    }
}

async fn prepare(app: &AppHandle, core: &Core, job_id: &str, issue: &Issue, config: &Config, cancel: &AtomicBool) -> Result<(), String> {
    let job = job_copy(core, job_id).ok_or("Çalışma kaydı kayboldu.")?;
    update_job(app, core, job_id, "checking", "Mevcut MR ve depo kontrol ediliyor");
    let gl = core.host(config)?;
    if let Some(existing) = gl.find_open_change(&job.branch).await? {
        let (iid, url) = (existing.number, existing.url);
        if job.mr_iid.is_none() {
            append_log(app, core, job_id, format!("Bu dal için açık MR bulundu, benimseniyor: {}", url));
            with_job(core, job_id, |job| { job.mr_iid = Some(iid); job.mr_url = Some(url.clone()); });
        }
    }
    check_cancel(cancel)?;
    let repo = Path::new(&config.workspace.repo_path);
    git(repo, &["rev-parse", "--is-inside-work-tree"]).await?;
    update_job(app, core, job_id, "preparing", "Worktree hazırlanıyor");
    git(repo, &["fetch", "origin", &job.base_branch]).await?;
    check_cancel(cancel)?;
    let worktree = Path::new(&config.workspace.workspace_root).join(&issue.id);
    if !worktree.exists() {
        let worktree_str = worktree.to_string_lossy().to_string();
        git(repo, &["worktree", "add", "-b", &job.branch, &worktree_str, &format!("origin/{}", job.base_branch)]).await?;
    } else {
        let actual = git(&worktree, &["branch", "--show-current"]).await?.trim().to_string();
        if actual != job.branch { return Err(format!("Worktree başka branch kullanıyor: {}", actual)); }
    }
    with_job(core, job_id, |job| job.worktree = worktree.to_string_lossy().to_string());
    publish(app, core);
    if !config.tracker.states.start.trim().is_empty() && issue.state != config.tracker.states.start {
        fail_soft(app, core, job_id, &format!("YouTrack durumu → {}", config.tracker.states.start),
            tracker_set_state(core, config, &issue.id, &config.tracker.states.start).await);
    }
    Ok(())
}

/// `Ok(true)`: kod değişmedi, pipeline yeniden koşturuldu → doğrudan izlemeye dönülür.
// Claude'un kurulum izni yok; testleri koşabilmesi için node_modules oturumdan önce önbellekten hazırlanır.
// Hata işi durdurmaz: Claude yine çalışır, check.sh aynı adımı kendisi tekrarlar.
async fn prepare_deps(app: &AppHandle, core: &Core, job_id: &str, config: &Config, worktree: &Path, issue_id: &str) {
    let dir = checks_dir(config);
    if dir.is_empty() { return; }
    let script = Path::new(&dir).join("deps.sh");
    if !script.exists() { return; }
    let mut command = Command::new(platform::bash_program());
    command.arg(&script).arg(worktree).current_dir(worktree).stdin(Stdio::null()).kill_on_drop(true);
    claude::set_script_env(&mut command, config, issue_id);
    let line = match timeout(Duration::from_secs(600), command.output()).await {
        Ok(Ok(out)) => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if out.status.success() { format!("Bağımlılıklar: {}", text) } else { format!("Uyarı: bağımlılıklar hazırlanamadı: {}", text) }
        }
        Ok(Err(e)) => format!("Uyarı: deps.sh çalışmadı: {}", e),
        Err(_) => "Uyarı: bağımlılık hazırlığı 10 dk'da bitmedi".to_string(),
    };
    append_log(app, core, job_id, line);
}

/// Klon tek dal izliyor (`remote.origin.fetch` yalnız master); düz `fetch origin` diğer dalları getirmez.
/// Başka dalda alınmış numara görülmezse kodlama istemi onu "boş" diye verir. Refspec açıkça tüm dalları alır.
const ALL_REMOTE_HEADS: &str = "+refs/heads/*:refs/remotes/origin/*";

/// Uzak dalların (isteğe bağlı biri hariç) güncel ağaçlarındaki migration yolları; git hatasında `None`.
/// Geçmiş değil son hal: bir dalda 107 → 108 yeniden adlandırıldıysa `--diff-filter=A` 108'i görmüyordu.
async fn remote_migrations(profile: &profile::ProjectProfile, worktree: &Path, except_branch: Option<&str>) -> Option<String> {
    remote_dir_paths(worktree, except_branch, profile.migration_dir()?).await
}

/// Tüm uzak dalların (`except_branch` hariç) güncel ağacında `dir` altındaki yollar.
async fn remote_dir_paths(worktree: &Path, except_branch: Option<&str>, dir: &str) -> Option<String> {
    let _ = git(worktree, &["fetch", "--quiet", "--prune", "origin", ALL_REMOTE_HEADS]).await;
    let refs = git(worktree, &["for-each-ref", "--format=%(refname)", "refs/remotes/origin"]).await.ok()?;
    let skip = except_branch.map(|b| format!("refs/remotes/origin/{}", b));
    let mut paths = String::new();
    for name in refs.lines().map(str::trim).filter(|r| !r.is_empty() && !r.ends_with("/HEAD") && Some(r.to_string()) != skip) {
        if let Ok(tree) = git(worktree, &["ls-tree", "--name-only", name, dir]).await { paths.push_str(&tree); paths.push('\n'); }
    }
    Some(paths)
}

/// İşin karar kayıtları: çalışma ağacında olup taban dalda olmayan `docs/decisions/D-*` dosyaları. Dalda
/// önceki turda commit edilmiş kayıt da sayılır (dalda commit edilmiş numara sonradan master'da da alınabilir).
async fn job_decisions(profile: &profile::ProjectProfile, worktree: &Path, base: &str) -> Vec<String> {
    let Some(dir) = profile.decision_dir() else { return Vec::new() };
    // Dalın kendi kayıtları, dalın ayrıldığı noktaya (merge-base) göre eklenenlerdir. Taban dalın güncel ucuyla kıyas,
    // tabanda sonradan yeniden adlandırılan başka işin kaydını bu işe ait sanıyordu (ör. taban dal bir karar kaydını
    // yeniden numaralandırdı; geride kalan dalda eski ad "kendi kaydı" sayıldı, Claude'a yanlış yeniden adlandırma verildi).
    let base_ref = format!("origin/{}", base);
    let fork = git(worktree, &["merge-base", &base_ref, "HEAD"]).await.map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty())
        .unwrap_or(base_ref);
    let in_base = git(worktree, &["ls-tree", "--name-only", &fork, dir]).await.unwrap_or_default();
    let names: Vec<String> = std::fs::read_dir(worktree.join(dir)).map(|dir| dir.filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default();
    rules::own_decisions_profile(profile, &names, &in_base)
}

async fn migrations_elsewhere(profile: &profile::ProjectProfile, worktree: &Path, branch: &str) -> Option<String> { remote_migrations(profile, worktree, Some(branch)).await }

/// Tüm uzak dallardaki migration'lardan bir sonraki boş numara; hata olursa ipucu verilmez.
async fn next_migration(profile: &profile::ProjectProfile, worktree: &Path) -> Option<u32> { rules::next_migration_number_profile(profile, &remote_migrations(profile, worktree, None).await?) }

/// Tüm uzak dallarda eklenmiş karar kayıtlarından bir sonraki boş `D-NNN`; hata olursa ipucu verilmez.
async fn next_decision(profile: &profile::ProjectProfile, worktree: &Path) -> Option<u32> {
    let dir = profile.decision_dir()?;
    let _ = git(worktree, &["fetch", "--quiet", "--prune", "origin", ALL_REMOTE_HEADS]).await;
    let paths = git(worktree, &["log", "--remotes=origin", "--diff-filter=A", "--name-only", "--format=", "--", dir]).await.ok()?;
    rules::next_decision_number_profile(profile, &paths)
}

/// MR'ın güncel başı ve o başın en son pipeline'ı (taze durumuyla). MR başı okunabiliyorsa o, okunamıyorsa yerel HEAD
/// esas alınır. `Ok((baş, None))`: okuma başarılı ama MR'da bu baş için hiç pipeline yok. `Err`: okuma hatası; 401/403 ve
/// diğer 4xx kalıcıdır (iş hemen durur), ağ hatası ve 5xx geçicidir. Eskiden her hata `None` dönüyor ve geçici sayılıyordu:
/// 403'te iş izlemeye dönüp sonunda yetki hatası yerine PIPELINE_TIMEOUT ile duruyordu.
async fn latest_mr_pipeline(core: &Core, config: &Config, job: &Job, worktree: &Path)
    -> Result<(Option<String>, Option<PipelineInfo>), CiReadError> {
    let Some(iid) = job.mr_iid else { return Ok((None, None)) };
    let gl = core.host(config).map_err(CiReadError::fatal)?;
    let local = git(worktree, &["rev-parse", "HEAD"]).await.ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    latest_mr_pipeline_on(&*gl, iid, local.as_deref()).await
}

async fn latest_mr_pipeline_on(gl: &dyn CodeHost, iid: u64, local_head: Option<&str>)
    -> Result<(Option<String>, Option<PipelineInfo>), CiReadError> {
    // MR okunamazsa geçici hatada yerel HEAD'e düşülür; yetki reddi ve diğer kalıcı hatalar hemen döner.
    let mr = match gl.change(iid).await {
        Ok(mr) => Some(mr),
        Err(e) => {
            let error = CiReadError::host(e, format!("{} okunamadı", gl.kind().change_label(iid)));
            if error.kind == rules::CiRead::Fatal { return Err(error); }
            None
        }
    };
    let mr_head = mr.as_ref().and_then(|m| m.head_sha.as_deref()).filter(|s| !s.is_empty()).map(str::to_string);
    let sha = mr_head.clone().or_else(|| local_head.map(str::to_string))
        .ok_or_else(|| CiReadError::transient(format!("{} başı ve yerel HEAD okunamadı", gl.kind().change_label(iid))))?;
    let list = gl.change_checks(iid).await
        .map_err(|e| CiReadError::host(e, format!("{} pipeline listesi okunamadı", gl.kind().change_label(iid))))?;
    let mut picked = pick_check(&list, &sha).map(PipelineInfo::from);
    if picked.is_none() {
        if let Some(mr) = mr.as_ref() {
            picked = mr.head_check.clone().map(PipelineInfo::from).filter(|p| p.sha == sha);
        }
    }
    if let Some(info) = picked.as_mut() {
        let id = info.id;
        let fresh = gl.check(id).await
            .map_err(|e| CiReadError::host(e, format!("Pipeline #{} güncel durumu okunamadı", id)))?;
        *info = fresh.map(PipelineInfo::from).filter(|p| p.sha == sha)
            .ok_or_else(|| CiReadError::transient(format!("Pipeline #{} artık MR başına ({}) ait değil", id, &sha[..sha.len().min(8)])))?;
    }
    Ok((mr_head, picked))
}

/// CI düzeltme istemine giden job logları (ilk üç düşen job).
async fn ci_fix_traces(gl: &dyn CodeHost, blocking: &[FailedJob]) -> Vec<(FailedJob, String)> {
    let mut traces = Vec::new();
    for failed in blocking.iter().take(3) {
        let trace = gl.job_log(failed.id, TRACE_CHARS).await.unwrap_or_else(|e| format!("(log alınamadı: {})", e));
        traces.push((failed.clone(), trace));
    }
    traces
}

#[derive(Debug)]
enum CiFixRefresh {
    Ready(PipelineInfo, Vec<(FailedJob, String)>),
    Rewatch(rules::StoredCiFix),
}

/// Güncel CI verisi okunamadı; `kind` geçici (izlemeye dönülür) ya da kalıcı (iş durur) ayrımıdır.
#[derive(Debug)]
struct CiReadError {
    kind: rules::CiRead,
    message: String,
}

impl CiReadError {
    /// GitLab okuma hatası: HTTP durumuna göre sınıflanır (401/403 ve diğer 4xx kalıcı).
    fn host(error: HostError, context: String) -> Self {
        Self { kind: if error.kind == HostErrorKind::Transient { rules::CiRead::Transient } else { rules::CiRead::Fatal },
            message: format!("{}: {}", context, error) }
    }
    /// Token okunamadı gibi yerel, tekrar denemekle geçmeyen hata.
    fn fatal(message: String) -> Self { Self { kind: rules::CiRead::Fatal, message } }
    /// HTTP durumu olmayan, bir sonraki izlemede düzelebilecek hata (ör. pipeline başka commit'e geçti).
    fn transient(message: String) -> Self { Self { kind: rules::CiRead::Transient, message } }
}

/// Kalıcı şemaya ve mevcut CI istemlerine geçiş sınırı.
fn persisted_failed_jobs(jobs: &[CheckJob]) -> (Vec<FailedJob>, Vec<FailedJob>) {
    let (blocking, tolerated) = select_failed_checks(jobs);
    (blocking.into_iter().map(Into::into).collect(), tolerated.into_iter().map(Into::into).collect())
}

fn watch_list_host_stop(error: &HostError) -> Option<String> {
    if error.kind == HostErrorKind::PermissionDenied {
        Some(ci_refresh_error(format!("Pipeline listesi okunamadı: {}", error)))
    } else { None }
}

#[cfg(test)]
fn note_watch_read(core: &Core, job_id: &str, what: &str, error: &str, streak: &mut Option<u32>) -> Result<u32, String> {
    note_watch_host_read(core, job_id, what, &providers::host_error_from_message(error.to_owned()), streak)
}

/// Slot sonrası ve saklı tur için aynı denetim: hiçbir eski job veya log taze sayılmaz.
async fn refresh_ci_fix(gl: &dyn CodeHost, stored: &PipelineInfo, mr_head: Option<&str>,
    latest: Option<&PipelineInfo>, infra_only: bool) -> Result<CiFixRefresh, CiReadError> {
    let gate = ci_fix_gate(stored.id, &stored.sha, mr_head, latest.map(|p| (p.id, p.status.as_str())));
    if gate != CiFixGate::Open { return Ok(CiFixRefresh::Rewatch(rules::StoredCiFix::Moved(gate))); }
    // Okuma hataları (yetki reddi dahil) `latest_mr_pipeline`'dan `Err` olarak gelir ve buraya ulaşmaz. `None` yalnız MR'da
    // bu baş için hiç pipeline olmadığını söyler: düşen pipeline listede yok, tur açılmaz, bir sonraki izlemede bakılır.
    let latest = latest.ok_or_else(|| CiReadError::transient(format!("Pipeline #{}: MR'da güncel baş için pipeline yok", stored.id)))?;
    let jobs = gl.check_jobs(latest.id).await
        .map_err(|e| CiReadError::host(e, format!("Pipeline #{} için güncel job listesi okunamadı", latest.id)))?;
    let (blocking, _) = persisted_failed_jobs(&jobs);
    let mut traces = Vec::new();
    for failed in &blocking {
        let trace = gl.job_log(failed.id, TRACE_CHARS).await
            .map_err(|e| CiReadError::host(e, format!("Pipeline #{} job {} (#{}): güncel log okunamadı", latest.id, failed.name, failed.id)))?;
        traces.push((failed.clone(), trace));
    }
    let infra_traces: Vec<_> = traces.iter().map(|(job, trace)| (job.id, trace.clone())).collect();
    let decision = rules::stored_ci_fix(stored.id, &stored.sha, mr_head, Some((latest.id, latest.status.as_str())),
        Some(&blocking), &infra_traces, infra_only);
    match decision {
        rules::StoredCiFix::Refresh => {
            let mut fresh = latest.clone();
            fresh.failed_jobs = blocking;
            traces.truncate(3);
            Ok(CiFixRefresh::Ready(fresh, traces))
        }
        // Tüm okumalar başarılı olduğunda Keep oluşmaz; yine de eski bilgiyle tur açılmaz.
        rules::StoredCiFix::Keep => Err(CiReadError::transient("Güncel CI düşüşü doğrulanamadı".into())),
        other => Ok(CiFixRefresh::Rewatch(other)),
    }
}

/// Güncel CI okuması: token alınamazsa kalıcı hata.
async fn read_ci_fix(core: &Core, config: &Config, stored: &PipelineInfo, mr_head: Option<&str>, latest: Option<&PipelineInfo>)
    -> Result<CiFixRefresh, CiReadError> {
    let gl = core.host(config).map_err(CiReadError::fatal)?;
    refresh_ci_fix(&*gl, stored, mr_head, latest, config.flow.ci_retry_infra_only).await
}

/// Ardışık CI okuma hatası sayacı yalnız aynı izleme dizisinde birikir: devam/yeniden deneme, işin her durması, yeni push
/// ve yeni pipeline sayacı sıfırlar. Yoksa önceki dizinin 2 hatası taşınır, "Kaldığı yerden devam et" sonrası ilk tek
/// geçici hata işi "3 kez okunamadı" diye durdururdu.
fn clear_ci_read_failures(job: &mut Job) { job.ci_read_failures = 0; }

fn reset_ci_read_failures(core: &Core, job_id: &str) { with_job(core, job_id, clear_ci_read_failures); }

/// Push edilen commit kaydı; yeni commit yeni pipeline demektir, okuma hatası sayacı sıfırlanır.
fn record_push(core: &Core, job_id: &str, sha: &str) {
    with_job(core, job_id, |job| {
        if !job.commits.iter().any(|c| c == sha) { job.commits.push(sha.to_string()); }
        clear_ci_read_failures(job);
    });
}

/// Okuma sonucunu ardışık hata sayacına işler. `Ok(Some(n))`: geçici hata, tur açılmaz ve izlemeye dönülür (n. hata);
/// `Ok(None)`: okuma başarılı; `Err`: sınır doldu ya da hata kalıcı (yetki reddi dahil), iş durur.
fn note_ci_read(core: &Core, job_id: &str, error: Option<&CiReadError>) -> Result<Option<u32>, String> {
    let read = error.map(|e| e.kind).unwrap_or(rules::CiRead::Ok);
    let previous = job_copy(core, job_id).map(|j| j.ci_read_failures).unwrap_or(0);
    let (count, step) = rules::ci_read_step(previous, read);
    with_job(core, job_id, |j| j.ci_read_failures = count);
    match (step, error) {
        (rules::CiReadStep::Rewatch, _) => Ok(Some(count)),
        (rules::CiReadStep::Stop, Some(e)) if e.kind == rules::CiRead::Transient =>
            Err(stop(stop_reason::INFRA_ERROR, rules::ci_read_limit_message(previous + 1, &e.message))),
        (rules::CiReadStep::Stop, Some(e)) => Err(ci_refresh_error(e.message.clone())),
        _ => Ok(None),
    }
}

/// İzleyicide zorunlu bir GitLab okuması (düşen pipeline'ın job listesi) hata verdi. Hata CI okuma sayacına işlenir:
/// geçici (ağ, zaman aşımı, gövde çözülemedi, 5xx/408/429) ise `Ok(n)` ve izleme sürer, üst üste
/// `CI_READ_FAILURE_LIMIT`'e varınca ya da kalıcı hatada (401/403, diğer 4xx) iş durur. `streak` dizinin başındaki
/// sayaçtır; okuma yeniden başarılı olunca (`watch_read_ok`) sayaç ona döner, izleyici öncesindeki hatalar silinmez.
fn note_watch_host_read(core: &Core, job_id: &str, what: &str, error: &HostError, streak: &mut Option<u32>) -> Result<u32, String> {
    if streak.is_none() { *streak = Some(job_copy(core, job_id).map(|j| j.ci_read_failures).unwrap_or(0)); }
    let read = CiReadError::host(error.clone(), what.to_string());
    Ok(note_ci_read(core, job_id, Some(&read))?.unwrap_or(0))
}

/// İzleyicinin okuması yeniden başarılı: kendi hata dizisi biter, sayaç dizi öncesindeki değere döner.
fn watch_read_ok(core: &Core, job_id: &str, streak: &mut Option<u32>) {
    if let Some(before) = streak.take() { with_job(core, job_id, |j| j.ci_read_failures = before); }
}

/// İzleyicide pipeline listesi okunamadı: 401/403 ise iş mevcut yetki/okuma durma yoluyla durur (`Some`), diğer
/// hatalar (ağ, 5xx) tekrar denenir (`None`).
#[cfg(test)]
fn watch_list_stop(error: &str) -> Option<String> {
    rules::is_permission_denied(error).then(|| ci_refresh_error(format!("Pipeline listesi okunamadı: {}", error)))
}

fn ci_refresh_error(error: String) -> String {
    stop(stop_reason::INFRA_ERROR, format!("{}; eski job/log bilgisiyle Claude CI düzeltme turu açılmadı. Güncel CI verisi okunabildiğinde yeniden deneyin.", error))
}

fn ci_refresh_rewatch_reason(decision: rules::StoredCiFix, latest: Option<&PipelineInfo>) -> String {
    match decision {
        rules::StoredCiFix::AllInfra => "güncel düşen job'ların hepsi altyapı kaynaklı".into(),
        rules::StoredCiFix::NoBlocking => "güncel düşen engelleyici job yok".into(),
        rules::StoredCiFix::Moved(CiFixGate::HeadMoved) => "MR başı değişti".into(),
        _ => latest.map(|p| format!("son pipeline #{}: {}", p.id, p.status)).unwrap_or_else(|| "güncel pipeline doğrulanamadı".into()),
    }
}

/// Saklı tur da (ortam onarımı, sınır beklemesi, yeniden deneme) Claude'a gitmeden aynı güncel CI denetiminden geçer.
/// `true`: tur atıldı, kullanılmayan hak geri verildi ve izleyiciye dönülür. Okuma hatası eski izlerle tur açmaz.
async fn stored_ci_fix_stale(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path) -> Result<bool, String> {
    let stored = match core.pending_fix.lock().unwrap().get(job_id) {
        Some(FixKind::Ci(pipeline, _)) => pipeline.clone(),
        Some(FixKind::Resume(_)) => match &job.pipeline {
            Some(p) if rules::resume_is_ci_round(job.ci_fix_open, &job.logs, p.id) => p.clone(),
            _ => return Ok(false),
        },
        _ => return Ok(false),
    };
    let read = latest_mr_pipeline(core, config, job, worktree).await;
    let latest = read.as_ref().ok().and_then(|(_, latest)| latest.clone());
    let refreshed = match read {
        Ok((mr_head, _)) => read_ci_fix(core, config, &stored, mr_head.as_deref(), latest.as_ref()).await,
        Err(error) => Err(error),
    };
    let decision = match refreshed {
        Ok(CiFixRefresh::Ready(fresh, traces)) => {
            note_ci_read(core, job_id, None)?;
            with_job(core, job_id, |j| j.pipeline = Some(fresh.clone()));
            append_log(app, core, job_id, format!("Saklı CI düzeltmesi güncel pipeline #{} ile yenilendi; düşen job'lar: {}.", fresh.id,
                fresh.failed_jobs.iter().map(|j| format!("{} {}", j.name, j.failure_reason)).collect::<Vec<_>>().join(", ")));
            core.pending_fix.lock().unwrap().insert(job_id.to_string(), FixKind::Ci(fresh, traces));
            return Ok(false);
        }
        Ok(CiFixRefresh::Rewatch(decision)) => { note_ci_read(core, job_id, None)?; Ok(decision) }
        Err(error) => Err(error),
    };
    // Tur Claude'a gitmeden atılır; okuma hatasında da tur oluşturulurken artırılan hak geri verilir.
    core.pending_fix.lock().unwrap().remove(job_id);
    with_job(core, job_id, |j| { j.ci_fix_open = Some(false); j.ci_round = rules::ci_round_refund(j.ci_round); });
    let line = match decision {
        Ok(decision) => format!("bayat ({})", ci_refresh_rewatch_reason(decision, latest.as_ref())),
        Err(error) => {
            let count = note_ci_read(core, job_id, Some(&error))?.unwrap_or(0);
            format!("için güncel CI verisi okunamadı ({}; ardışık okuma hatası {}/{})", error.message, count, rules::CI_READ_FAILURE_LIMIT)
        }
    };
    append_log(app, core, job_id, format!("Saklı CI düzeltmesi (pipeline #{}) {}; Claude'a gönderilmedi, izlemeye dönüldü.", stored.id, line));
    Ok(true)
}

/// Kodlama/düzeltme turu; sonraki aşamayı döner (yerel kontroller, CI düzeltmesinde pipeline yeniden koştuysa izleme,
/// ortam onarıldıysa aynı aşama).
async fn code_round(app: &AppHandle, core: &Core, job_id: &str, issue: &Issue, config: &Config, worktree: &Path, cancel: &AtomicBool) -> Result<Phase, String> {
    if worktree.as_os_str().is_empty() || !worktree.exists() { return Err("Worktree yok; işi baştan başlatın.".into()); }
    let job = job_copy(core, job_id).ok_or("Çalışma kaydı kayboldu.")?;
    let dir = checks_dir(config);
    let mut pending = core.pending_fix.lock().unwrap().remove(job_id);
    if let Some(FixKind::Rework(text)) = &mut pending {
        if let Some(note) = rework_base_sync(app, core, job_id, &job, config, worktree).await? { text.push_str(&note); }
    }
    // Büyük iş kapısı yalnız ilk kodlama turunda; kullanıcı "tek parça devam" dediyse bir daha sorulmaz.
    let split_lines = if job.acknowledged.iter().any(|a| a == stop_reason::SPLIT_PROPOSED) { 0 } else { config.flow.split_guard_lines };
    let (label, prompt, status, message) = match &pending {
        None => ("coding".to_string(), prompts::coding_profile(config.profile(), issue, &job.branch, &job.base_branch, &dir, next_decision(config.profile(), worktree).await, next_migration(config.profile(), worktree).await, split_lines), "coding", "Claude Code çalışıyor".to_string()),
        Some(FixKind::Unsplit) => ("coding".to_string(), format!("Kullanıcı bölme önerini gördü ve işi TEK PARÇA sürdürmeye karar verdi; bölme önerme, işi eksiksiz uygula.\n\n{}",
            prompts::coding_profile(config.profile(), issue, &job.branch, &job.base_branch, &dir, next_decision(config.profile(), worktree).await, next_migration(config.profile(), worktree).await, 0)), "coding", "Claude Code çalışıyor (tek parça)".to_string()),
        Some(FixKind::Completeness(problems)) => (format!("fixing-{}", job.fix_round), prompts::fix_completeness_profile(config.profile(), issue, problems, &dir), "fixing", format!("Claude kabul ölçütü çizelgesini ve test kanıtını tamamlıyor (tur {}/{})", job.fix_round, config.flow.max_fix_rounds)),
        Some(FixKind::Checks(summary, related)) => (format!("fixing-{}", job.fix_round), prompts::fix_checks_profile(config.profile(), issue, job.fix_round, config.flow.max_fix_rounds, summary, related, &dir), "fixing", format!("Claude yerel kontrol hatalarını düzeltiyor (tur {}/{})", job.fix_round, config.flow.max_fix_rounds)),
        Some(FixKind::Unlisted(unlisted, missing)) => (format!("fixing-{}", job.fix_round), prompts::fix_unlisted(issue, unlisted, missing), "fixing", format!("Claude rapor uyuşmazlığını gideriyor (tur {}/{})", job.fix_round, config.flow.max_fix_rounds)),
        Some(FixKind::Review(verdict)) => (format!("fixing-{}", job.fix_round), prompts::fix_review_profile(config.profile(), issue, verdict, job.review_round, config.flow.max_review_rounds, &dir), "fixing", format!("Claude tamlık eksiklerini tamamlıyor (tur {}/{})", job.fix_round, config.flow.max_fix_rounds)),
        Some(FixKind::Conflict(files)) => (format!("fixing-{}", job.fix_round), prompts::fix_conflict_profile(config.profile(), issue, &job.base_branch, files, &dir), "fixing", "Claude birleştirme çakışmasını çözüyor".to_string()),
        Some(FixKind::Ci(pipeline, traces)) => (format!("ci-fixing-{}", job.ci_round), prompts::ci_fix_profile(config.profile(), issue, job.ci_round, config.flow.max_ci_rounds, pipeline, traces, &dir), "ci_fixing", format!("Claude CI hatasını düzeltiyor (tur {}/{})", job.ci_round, config.flow.max_ci_rounds)),
        Some(FixKind::Resume(msg)) => ("resume".to_string(), prompts::resume_profile(config.profile(), issue, msg, &job.logs.iter().rev().take(5).rev().cloned().collect::<Vec<_>>(), &dir), "fixing", "Claude kaldığı yerden devam ediyor".to_string()),
        Some(FixKind::Rework(text)) => ("rework".to_string(), prompts::rework_profile(config.profile(), issue, text, &dir), "fixing", "Claude kullanıcı talimatını uyguluyor".to_string()),
        Some(FixKind::Migration(clashes, next)) => (format!("fixing-{}", job.fix_round), prompts::fix_migration_profile(config.profile(), issue, clashes, *next, &dir), "fixing", format!("Claude migration numarasını değiştiriyor (tur {}/{})", job.fix_round, config.flow.max_fix_rounds)),
        Some(FixKind::Decision(clashes, next)) => (format!("fixing-{}", job.fix_round), prompts::fix_decision_profile(config.profile(), issue, clashes, *next, &dir), "fixing", format!("Claude karar kaydı numarasını değiştiriyor (tur {}/{})", job.fix_round, config.flow.max_fix_rounds)),
        Some(FixKind::Bench(summary)) => (format!("fixing-{}", job.fix_round), prompts::fix_bench_profile(config.profile(), issue, summary, &dir), "fixing", format!("Claude benchmark gerilemesini inceliyor (tur {}/{})", job.fix_round, config.flow.max_fix_rounds)),
    };
    let message = if config.agent.backend == "codex" { message.replace("Claude Code", "Codex").replace("Claude", "Codex") } else { message };
    update_job(app, core, job_id, status, message);
    prepare_deps(app, core, job_id, config, worktree, &job.issue_id).await;
    let is_first = !job.session_started;
    let full_turns = is_first || matches!(pending, Some(FixKind::Unsplit));
    let max_turns = if full_turns { config.agent.max_turns } else { (config.agent.max_turns / 2).max(20) };
    // Düzeltme turları da görsel doğrulama gibi uzun adımlar içerebilir; tam süre tanınır.
    let timeout_minutes = config.agent.timeout_minutes.max(10);
    let mut run = ClaudeRun {
        label: label.clone(), issue_id: issue.id.clone(), prompt,
        session: if is_first { SessionMode::New(job.session_id.clone()) } else { SessionMode::Resume(job.session_id.clone()) },
        max_turns, timeout: Duration::from_secs(timeout_minutes * 60), tools: ToolProfile::Coding, schema: Some(prompts::REPORT_SCHEMA),
    };
    // Oturum Claude başlar başlamaz vardır; bitince işaretlenirse yarıda kesilen ilk koşudan sonra aynı kimlikle
    // yeniden `--session-id` denenir ve "Session ID ... is already in use" ile düşer.
    if is_first && config.agent.backend == "claude" { with_job(core, job_id, |job| job.session_started = true); }
    let mut outcome = run_agent((app, core, job_id), config, worktree, &mut run, cancel, |line| append_log(app, core, job_id, line)).await;
    if let Err(error) = &outcome {
        if is_first && error.contains("already in use") {
            append_log(app, core, job_id, "Oturum önceki (yarıda kalan) koşudan duruyor; kaldığı yerden sürdürülüyor.".into());
            run.session = SessionMode::Resume(job.session_id.clone());
            outcome = run_agent((app, core, job_id), config, worktree, &mut run, cancel, |line| append_log(app, core, job_id, line)).await;
        }
    }
    if let Err(error) = &outcome {
        let lower = error.to_lowercase();
        // "You've hit your session limit" oturum kaybı değildir; oturum yenilenmez, iş sınırı bekler.
        if !is_first && !rules::is_usage_limit_error(error) && (lower.contains("session") || lower.contains("resume") || lower.contains("conversation")) {
            let fresh = Uuid::new_v4().to_string();
            append_log(app, core, job_id, format!("Oturum devam ettirilemedi, yeni oturum açılıyor: {}", error));
            with_job(core, job_id, |job| job.session_id = fresh.clone());
            run.session = SessionMode::New(fresh);
            run.prompt = format!("{}\n\nNOT: Önceki oturum kaybedildi; worktree'deki mevcut değişiklikler senin önceki işin, `git status`/`git diff` ile gözden geçirip devam et.", run.prompt);
            run.max_turns = config.agent.max_turns;
            outcome = run_agent((app, core, job_id), config, worktree, &mut run, cancel, |line| append_log(app, core, job_id, line)).await;
        }
    }
    // Geçici bağlantı/servis hatası (uyku, zaman aşımı, aşırı yük): bekleyip aynı oturumu kısa istemle sürdür.
    let mut outcome = retry_transient(app, core, job_id, config, worktree, &mut run, cancel, outcome, OnTransient::ResumeSession(
        "Önceki yanıtın bağlantı kesildiği için yarım kaldı. Worktree'deki değişiklikleri `git status`/`git diff` ile gözden geçir, kaldığın yerden devam et ve işi bitirince raporu istenen şemada ver."),
        |line| append_log(app, core, job_id, line), |line| append_log(app, core, job_id, line), |_| {}).await;
    // Süre sınırı test beklerken doldu (ör. yavaşlayan pytest): süreçler ve test yığını kapatıldı; aynı oturum bir
    // kez kendiliğinden sürdürülür. İkinci zaman aşımı her zamanki gibi durdurur.
    if outcome.as_ref().err().is_some_and(|e| rules::is_test_wait_timeout(e)) && !cancel.load(Ordering::SeqCst) {
        append_log(app, core, job_id, "Süre sınırı test beklerken doldu; testler ve test yığını kapatıldı, oturum bir kez kendiliğinden sürdürülüyor.".into());
        let session = match &run.session { SessionMode::New(id) | SessionMode::Resume(id) => id.clone() };
        run.session = SessionMode::Resume(session);
        run.prompt = prompts::TEST_WAIT_RESUME.into();
        let resumed = run_agent((app, core, job_id), config, worktree, &mut run, cancel, |line| append_log(app, core, job_id, line)).await;
        outcome = retry_transient(app, core, job_id, config, worktree, &mut run, cancel, resumed, OnTransient::ResumeSession(
            "Önceki yanıtın bağlantı kesildiği için yarım kaldı. Worktree'deki değişiklikleri `git status`/`git diff` ile gözden geçir, kaldığın yerden devam et ve işi bitirince raporu istenen şemada ver."),
            |line| append_log(app, core, job_id, line), |line| append_log(app, core, job_id, line), |_| {}).await;
    }
    with_job(core, job_id, |job| job.session_started = true);
    // Kullanım sınırı: iş bekler; sınır kalkınca aynı turun (ör. düzeltme turu) istemi yeniden verilsin diye sebep saklanır.
    if let (Err(error), Some(kind)) = (&outcome, &pending) {
        if rules::is_usage_limit_error(error) { core.pending_fix.lock().unwrap().insert(job_id.to_string(), kind.clone()); }
    }
    let outcome = outcome?;
    note_claude(core, job_id, &outcome);
    if outcome.subtype == "error_max_turns" {
        return Err(stop(stop_reason::CLAUDE_BLOCKED, format!("Claude tur sınırına ulaştı ({} tur).", outcome.num_turns)));
    }
    let mut report = match extract_report(outcome.structured.as_ref(), &outcome.text) {
        Ok(report) => report,
        Err(first_error) => {
            append_log(app, core, job_id, format!("{} Rapor yeniden isteniyor.", first_error));
            let mut reporter = ClaudeRun { label: "reporter".into(), issue_id: issue.id.clone(), prompt: prompts::reporter().into(),
                session: SessionMode::Resume(job_copy(core, job_id).map(|j| j.session_id).unwrap_or(job.session_id.clone())),
                max_turns: 5, timeout: Duration::from_secs(300), tools: ToolProfile::Coding, schema: Some(prompts::REPORT_SCHEMA) };
            let second = run_agent((app, core, job_id), config, worktree, &mut reporter, cancel, |line| append_log(app, core, job_id, line)).await?;
            note_claude(core, job_id, &second);
            extract_report(second.structured.as_ref(), &second.text)?
        }
    };
    report.files = report.files.into_iter().map(|p| p.trim().trim_start_matches("./").to_string()).filter(|p| !p.is_empty()).collect();
    let unsafe_paths: Vec<String> = report.files.iter().filter(|p| !safe_rel_path(p)).cloned().collect();
    if !unsafe_paths.is_empty() {
        append_log(app, core, job_id, format!("Güvensiz yollar atıldı: {}", unsafe_paths.join(", ")));
        report.files.retain(|p| safe_rel_path(p));
    }
    let usage = if outcome.session_id.is_some() {
        format!("{} giriş / {} çıkış token (önbellek {}); USD bilinmiyor", outcome.input_tokens, outcome.output_tokens, outcome.cached_input_tokens)
    } else { format!("{:.2} USD", outcome.cost_usd) };
    append_log(app, core, job_id, format!("Rapor alındı: {} dosya · başlık: {} · {} · {} tur", report.files.len(), report.commit_title, usage, outcome.num_turns));
    for problem in rules::validate_report_profile(config.profile(), &report, &issue.id) { append_log(app, core, job_id, format!("Rapor notu: {}", problem)); }
    let status_value = report.status.clone();
    let blocked = report.blocked_reason.clone();
    with_job(core, job_id, |job| { job.claude_notes = report.mr.notes.clone(); job.report = Some(report); });
    publish(app, core);
    if status_value != "done" {
        // CI turunda Claude değişiklik yapmadan durduysa (ilgisiz/kararsız hata): pipeline'ı yeniden koştur, durma.
        let is_ci = matches!(pending, Some(FixKind::Ci(..)));
        let clean = git(worktree, &["status", "--porcelain"]).await.map(|s| s.trim().is_empty()).unwrap_or(false);
        let sha = git(worktree, &["rev-parse", "HEAD"]).await.unwrap_or_default().trim().to_string();
        let reruns = job_copy(core, job_id).map(|j| j.ci_retried_shas.iter().filter(|s| **s == sha).count()).unwrap_or(99);
        // Ayar açıkken Claude'un "kararsız" yargısı tek başına koşu harcatmaz: yalnız altyapı düşüşü, commit başına bir kez.
        let all_infra = match &pending { Some(FixKind::Ci(p, _)) => rules::ci_failures_all_infra(&p.failed_jobs, &[]), _ => false };
        if is_ci && clean && rules::ci_rerun_after_blocked(config.flow.ci_retry_infra_only, all_infra, reruns) {
            if let Some(iid) = job.mr_iid {
                if let Some(host) = core.host(config).ok().filter(|h| h.capabilities().can_create_pipeline) {
                    match host.create_change_check(iid).await {
                        Ok(new_run) => {
                            let new_id = new_run.id;
                            with_job(core, job_id, |j| { j.ci_retried_shas.push(sha.clone()); j.ci_round = j.ci_round.saturating_sub(1); clear_ci_read_failures(j); });
                            append_log(app, core, job_id, format!("Claude değişiklik gerektirmeyen ilgisiz/kararsız hata bildirdi; pipeline #{} yeniden başlatıldı: {}", new_id, blocked.clone().unwrap_or_default().chars().take(300).collect::<String>()));
                            return Ok(Phase::WatchCi);
                        }
                        // Yetki yoksa Claude engeli ya da ortam onarımı değildir: iş açık GitLab mesajıyla durur.
                        Err(CheckCreateError::NoPermission { status, body }) => {
                            let web_url = match &pending { Some(FixKind::Ci(p, _)) => p.web_url.clone(), _ => String::new() };
                            return Err(stop(stop_reason::INFRA_ERROR, providers::check_rerun_denied_message(config.host.kind, status, &body, &web_url)));
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        let reason = blocked.unwrap_or_else(|| "sebep verilmedi".into());
        // Büyük iş kapısı: Claude kod yazmadan bölme önerdi; karar kullanıcının (böl ya da tek parça devam).
        if status_value == "split" && split_lines > 0 && matches!(pending, None) {
            let plan = job_copy(core, job_id).and_then(|j| j.report).and_then(|r| r.split_plan).filter(|p| !p.trim().is_empty()).unwrap_or(reason);
            append_log(app, core, job_id, format!("Bölme önerisi: {}", plan.trim()));
            return Err(stop(stop_reason::SPLIT_PROPOSED, format!(
                "İş {} satırı aşacak görünüyor; Claude kod yazmadan bölme önerdi. İşi YouTrack'te bölüp bunu kapatın ya da \"Tek parça devam et\" deyin. Öneri: {}",
                split_lines, tail_chars(plan.trim(), 1500))));
        }
        // Sebep ortamsa (Docker, Colima, bellek, port) kod sorunu değildir: ön kontrol onarır, Claude bir kez sürdürür.
        // İkinci kez ya da onarım yapılamıyorsa iş altyapı hatasıyla durur; "Claude engellendi" diye kullanıcıya düşmez.
        if rules::blocked_reason_is_infra(&reason) {
            let short = tail_chars(&reason, 300);
            // Yarıda kalan tur bir düzeltme turuysa (kontrol, inceleme, CI, kullanıcı talimatı) aynı istem yeniden verilir;
            // `Resume`a çevrilince turun bağlamı (düşen testler, eksikler) kayboluyordu.
            let product = &config.profile().product;
            let next = match pending.clone() {
                Some(kind) if !matches!(kind, FixKind::Resume(_)) => {
                    append_log(app, core, job_id, "Ortam onarılınca yarıda kalan turun istemi yeniden verilecek.".into());
                    kind
                }
                _ => FixKind::Resume(format!(
                    "Önceki turda ortam yüzünden durdun ({}). {product} ortamı denetleyip onardı (preflight --fix). Kaldığın yerden devam et; ortam hâlâ çalışmıyorsa raporu yine `blocked` ver ve sebebi yaz.", short)),
            };
            append_log(app, core, job_id, format!("Claude ortam yüzünden durdu ({}); ortam onarılıp tur bir kez sürdürülecek.", short));
            return match repair_and_requeue(app, core, job_id, config, worktree, cancel, &short, next).await? {
                Some(phase) => Ok(phase),
                None => Err(stop(stop_reason::INFRA_ERROR, format!("Claude ortam yüzünden durdu ve ön kontrol betiği olmadığı için ortam onarılamadı: {}", short))),
            };
        }
        return Err(stop(stop_reason::CLAUDE_BLOCKED, format!("Claude işi tamamlayamadı ({}): {}", status_value, reason)));
    }
    // Eksiksizlik kapısı: kabul ölçütü çizelgesi ve yeni/değişen testlerin koşu kanıtı. Eksikse rapor kabul edilmez.
    let report = job_copy(core, job_id).and_then(|j| j.report).unwrap_or_default();
    let mut problems = rules::criteria_problems(&report.criteria);
    // Test dosyaları gerçek farktan (taban ayrım noktasından çalışma ağacına ve izlenmeyen dosyalar) alınır; rapordaki
    // `files` listesi de eklenir. Raporda adı geçmeyen yeni test de bu turda kanıt ister.
    let fork = review_base(worktree, &job.base_branch).await;
    let mut test_files: Vec<String> = git(worktree, &["diff", "--name-only", &fork]).await.unwrap_or_default().lines()
        .chain(git(worktree, &["ls-files", "--others", "--exclude-standard"]).await.unwrap_or_default().lines())
        .map(|l| l.trim().to_string()).chain(report.files.iter().cloned())
        .filter(|p| !p.is_empty() && rules::is_test_file(p) && worktree.join(p).is_file()).collect();
    test_files.sort();
    test_files.dedup();
    let unrun = rules::tests_without_run_evidence(&test_files, &report.mr.tests_run);
    for file in &unrun { problems.push(format!("koşu kanıtı yok: `{}` (komutu ve sonuç satırını `tests_run`'a yaz)", file)); }
    if problems.is_empty() { return Ok(Phase::LocalChecks); }
    if job.acknowledged.iter().any(|a| a == stop_reason::INCOMPLETE) {
        // Kullanıcı eksik çizelge/kanıtı kabul etti ("Onayla ve devam et"); eksikler MR notuna yazılır.
        let note = format!("Kullanıcı onayıyla kabul edilen eksik çizelge/test kanıtı: {}", problems.join("; "));
        append_log(app, core, job_id, note.clone());
        with_job(core, job_id, |job| if let Some(r) = job.report.as_mut() { if !r.mr.notes.contains(&note) { r.mr.notes.push_str(&format!("\n- {}", note)); } });
        return Ok(Phase::LocalChecks);
    }
    append_log(app, core, job_id, format!("Rapor kabul edilmedi: {}", problems.join(" | ")));
    // Testler ortam yüzünden koşulamadıysa önce ortam onarılır (R1b); onarım yoksa normal düzeltme turu açılır,
    // Slipway'in yerel kontrolleri tüm takımı zaten ayrıca koşar.
    if !unrun.is_empty() && rules::unrun_tests_blamed_on_infra(&unrun, &report.mr.tests_run) {
        let key = format!("{}#claude", job_id);
        if core.infra_retried.lock().unwrap().contains(&key) {
            return Err(stop(stop_reason::INFRA_ERROR, format!("Ortam onarımından sonra da yeni testler ortam yüzünden koşulamadı: {}", unrun.join(", "))));
        }
        append_log(app, core, job_id, "Yeni testler ortam yüzünden koşulamamış; ortam onarılıp \"koş ve kanıtla\" turu açılacak.".into());
        if let Some(phase) = repair_and_requeue(app, core, job_id, config, worktree, cancel, "yeni testler koşulamadı", FixKind::Completeness(problems.clone())).await? {
            return Ok(phase);
        }
        core.infra_retried.lock().unwrap().remove(&key);
    }
    if rules::completeness_round_is_free(&report.criteria, job.criteria_grace_used) {
        // Eski şemayla başlamış iş: çizelgeyi tamamlama turu `max_fix_rounds` hakkından düşmez (iş başına bir kez).
        with_job(core, job_id, |job| job.criteria_grace_used = true);
        append_log(app, core, job_id, "Raporda kabul ölçütü çizelgesi yok; tamamlama turu düzeltme hakkından düşmeyecek (bir kez).".into());
        core.pending_fix.lock().unwrap().insert(job_id.to_string(), FixKind::Completeness(problems));
        return Ok(Phase::Code);
    }
    queue_fix(core, job_id, config, FixKind::Completeness(problems))?;
    Ok(Phase::Code)
}

/// Ortam arızası yüzünden yarım kalan Claude turu için R1b yolu: ön kontrol (`preflight.sh --fix`) ortamı onarır, `next`
/// istemi bir kez yeniden verilir. Aynı akış koşusunda ikinci kez gelinirse iş altyapı hatasıyla durur. Ön kontrol betiği
/// yoksa `None` (karar çağırana kalır).
async fn repair_and_requeue(app: &AppHandle, core: &Core, job_id: &str, config: &Config, worktree: &Path, cancel: &AtomicBool,
    short: &str, next: FixKind) -> Result<Option<Phase>, String> {
    if !core.infra_retried.lock().unwrap().insert(format!("{}#claude", job_id)) {
        return Err(stop(stop_reason::INFRA_ERROR, format!("Ortam onarımından sonra da Claude ortam yüzünden ilerleyemedi: {}", short)));
    }
    if !preflight(app, core, job_id, config, worktree, cancel).await? { return Ok(None); }
    core.preflight_fresh.lock().unwrap().insert(job_id.to_string());
    core.pending_fix.lock().unwrap().insert(job_id.to_string(), next);
    Ok(Some(Phase::Code))
}

/// Geçici Claude hatasından sonra ne yapılır: aynı oturumu verilen kısa istemle sürdür (kodlama) ya da yeni oturumla
/// aynı istemi tekrarla (salt okuma: inceleme, devam önerisi).
enum OnTransient { ResumeSession(&'static str), NewSession }

/// Geçici bağlantı/servis hatasında (`rules::is_transient_claude_error`) `transient_retry_wait_secs` aralıklarıyla bekleyip
/// yeniden koşar. Kodlama turu, inceleme ve devam önerisi bu tek yardımcıyı kullanır; kullanım sınırı geçici sayılmaz.
async fn retry_transient(app: &AppHandle, core: &Core, job_id: &str, config: &Config, worktree: &Path, run: &mut ClaudeRun, cancel: &AtomicBool,
    mut outcome: Result<AgentOutcome, String>, mode: OnTransient, notice: impl Fn(String), mut lines: impl FnMut(String) + Send,
    mut new_session: impl FnMut(&str)) -> Result<AgentOutcome, String> {
    let mut attempt = 0;
    while let Err(error) = &outcome {
        if cancel.load(Ordering::SeqCst) || !rules::is_transient_claude_error(error) { break; }
        attempt += 1;
        let Some(wait) = rules::transient_retry_wait_secs(attempt) else { break };
        notice(format!("Geçici Claude hatası ({}), {} sn sonra yeniden denenecek (deneme {}): {}", run.label, wait, attempt, error.chars().take(200).collect::<String>()));
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(wait) && !cancel.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        if cancel.load(Ordering::SeqCst) { break; }
        match &mode {
            OnTransient::ResumeSession(prompt) => {
                let session = match &run.session { SessionMode::New(id) | SessionMode::Resume(id) => id.clone() };
                run.session = SessionMode::Resume(session);
                run.prompt = (*prompt).to_string();
            }
            OnTransient::NewSession => {
                let id = Uuid::new_v4().to_string();
                new_session(&id);
                run.session = SessionMode::New(id);
            }
        }
        outcome = run_agent((app, core, job_id), config, worktree, run, cancel, &mut lines).await;
    }
    outcome
}

/// Ön kontrol (`<kontrol klasörü>/preflight.sh --fix <worktree>`): Docker/Colima, VM belleği, amd64 öykünmesi, imajlar, disk
/// ve artık yığınlar Claude turu ya da 15-45 dk'lık kontrol harcanmadan denetlenip onarılır. Betik yoksa atlanır (`false`).
/// Çıkış 0 değilse iş altyapı hatasıyla durur; mesaj betiğin son satırıdır.
async fn preflight(app: &AppHandle, core: &Core, job_id: &str, config: &Config, worktree: &Path, cancel: &AtomicBool) -> Result<bool, String> {
    let dir = checks_dir(config);
    if dir.is_empty() { return Ok(false); }
    let Some(script_name) = config.profile().checks.as_ref().and_then(|c| c.preflight.as_deref()) else { return Ok(true) };
    let script = Path::new(&dir).join(script_name);
    if !script.exists() {
        append_log(app, core, job_id, format!("Ön kontrol betiği yok ({}); atlandı.", script.display()));
        return Ok(false);
    }
    let script = checks_script(config, script_name).map_err(|e| stop(stop_reason::INFRA_ERROR, format!("checks.preflight: {e}")))?;
    // İki iş aynı anda `colima start` ya da yığın temizliği yapmasın.
    let _guard = PREFLIGHT_LOCK.lock().await;
    check_cancel(cancel)?;
    let job = job_copy(core, job_id);
    let issue_id = job.as_ref().map(|j| j.issue_id.clone()).unwrap_or_default();
    let mut command = Command::new(platform::bash_program());
    command.arg(&script).arg("--fix").arg(worktree).current_dir(&dir).stdin(Stdio::null()).kill_on_drop(true);
    claude::set_script_env(&mut command, config, &issue_id);
    for (key, value) in rules::script_env(&config.workspace.node_bin_dir, None) { command.env(key, value); }
    let child = command.output();
    tokio::pin!(child);
    let output = tokio::select! {
        result = timeout(Duration::from_secs(15 * 60), &mut child) => match result {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => return Err(stop(stop_reason::INFRA_ERROR, format!("Ön kontrol başlatılamadı: {}", e))),
            Err(_) => return Err(stop(stop_reason::INFRA_ERROR, "Ön kontrol 15 dakika içinde bitmedi.")),
        },
        _ = async { while !cancel.load(Ordering::SeqCst) { sleep(Duration::from_millis(250)).await; } } =>
            return Err("Ön kontrol kullanıcı tarafından durduruldu.".into()),
    };
    let stdout = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    match rules::preflight_result(output.status.code().unwrap_or(-1), &stdout, &stderr) {
        Ok(summary) => { append_log(app, core, job_id, format!("Ön kontrol: {}", summary)); Ok(true) }
        Err(message) => Err(stop(stop_reason::INFRA_ERROR, message)),
    }
}

static PREFLIGHT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Özetin gösterdiği adım logları ve failures.md koşu klasörünün dışındaysa (koşu klasörünü kullanmayan eski ya da
/// başka bir kontrol betiği, ortak klasöre yazar ve sonraki koşu üzerine yazar) koşu klasörüne kopyalanır ve özetteki
/// yollar kopyaları gösterir. check.sh artık koşu klasörüne yazdığı için onun dosyaları yerinde kalır.
fn snapshot_check_files(summary: &mut CheckSummary, dir: &Path) {
    if fs::create_dir_all(dir).is_err() { return; }
    let copy = |path: &mut String| {
        if path.is_empty() { return; }
        let source = PathBuf::from(&*path);
        if source.starts_with(dir) { return; }
        let Some(name) = source.file_name() else { return };
        let target = dir.join(name);
        // Aynı dosyaya iki ayrı yazımla (sembolik bağ) ulaşılırsa kendi üstüne kopyalanmasın.
        let same = source == target || matches!((fs::canonicalize(&source), fs::canonicalize(&target)), (Ok(a), Ok(b)) if a == b);
        if !same && fs::copy(&source, &target).is_ok() { *path = target.to_string_lossy().to_string(); }
    };
    copy(&mut summary.failures_md);
    for step in summary.steps.iter_mut() { copy(&mut step.log_path); }
}

/// Aynı anda tek `colima start` (taban ve dal ölçümü ya da iki iş aynı anda isteyebilir).
static COLIMA_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn docker_ready(config: &Config, issue_id: &str) -> bool {
    let mut command = Command::new("docker");
    command.arg("info").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    claude::set_script_env(&mut command, config, issue_id);
    matches!(timeout(Duration::from_secs(20), command.status()).await, Ok(Ok(status)) if status.success())
}

/// Kontrol ve ölçüm Docker ister. Bilgisayar yeniden başlayınca Colima kapalı kalıyor (iş bu yüzden
/// durabiliyor): erişilemezse bir kez `colima start` denenir, `docker info` en çok 2 dk beklenir; olmazsa altyapı hatası.
async fn ensure_docker(app: &AppHandle, core: &Core, job_id: &str, config: &Config, issue_id: &str) -> Result<(), String> {
    if docker_ready(config, issue_id).await { return Ok(()); }
    let _guard = COLIMA_LOCK.lock().await;
    if docker_ready(config, issue_id).await { return Ok(()); }
    // Colima yalnız macOS'ta ve kuruluysa başlatılır; Windows/Linux'ta Docker'ı kullanıcı açar, Slipway yalnız denetler.
    let job_path = claude::job_env(config, issue_id).into_iter().find(|(k, _)| k == "PATH").map(|(_, v)| v).unwrap_or_default();
    let Some(colima) = platform::colima_path(&job_path) else {
        return Err(stop(stop_reason::INFRA_ERROR, "Docker erişilemiyor. Docker'ı (Docker Desktop ya da docker servisi) açıp işi yeniden deneyin."));
    };
    append_log(app, core, job_id, format!("Docker erişilemiyor; Colima başlatılıyor ({}).", colima.display()));
    let mut command = Command::new(&colima);
    command.arg("start").stdin(Stdio::null()).kill_on_drop(true);
    claude::set_script_env(&mut command, config, issue_id);
    let started = match timeout(Duration::from_secs(600), command.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(tail_chars(String::from_utf8_lossy(&out.stderr).trim(), 300)),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("10 dk içinde bitmedi".into()),
    };
    for _ in 0..24 {
        if docker_ready(config, issue_id).await {
            append_log(app, core, job_id, "Colima açıldı, Docker hazır.".into());
            return Ok(());
        }
        sleep(Duration::from_secs(5)).await;
    }
    Err(stop(stop_reason::INFRA_ERROR, format!("Docker erişilemiyor ve Colima açılamadı{}. Elle: colima start --memory 11 --cpu 4",
        started.err().map(|e| format!(" ({})", e)).unwrap_or_default())))
}

/// Koşu klasöründen büyük ara dosyaları (junit, vitest raporu) siler; özet ve loglar kalır (`rules::run_file_prunable`).
fn prune_run_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.filter_map(|e| e.ok()) {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
        if !meta.is_file() { continue; }
        if entry.file_name().to_str().is_some_and(|name| rules::run_file_prunable(name, meta.len())) { let _ = fs::remove_file(entry.path()); }
    }
}

/// Taban sınıflandırması yapılamadıysa (`baseline: skipped/partial`, eski özette `unknown`) düşen testler Claude'a
/// gitmeden önce tabanda bir kez doğrulanır: kabuğun `baseline.sh`'i yalnız o testleri taban worktree'de koşar ve aynı
/// koşu klasöründeki out.json'u yeniden yazar. Betik yoksa, süre biterse ya da yeni özet okunamazsa eldeki özet kalır;
/// doğrulanamayan testler Claude'a "tabanda doğrulanamadı" notuyla gider (`prompts::fix_checks`).
#[allow(clippy::too_many_arguments)]
async fn verify_on_base(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path, run: &rules::CheckRunPaths,
    limits: &rules::CheckLimits, summary: CheckSummary, targets: &[FailedTest], cancel: &AtomicBool) -> Result<CheckSummary, String> {
    let dir = checks_dir(config);
    let script = Path::new(&dir).join("baseline.sh");
    let names: Vec<String> = targets.iter().take(5).map(|t| if t.name.is_empty() { t.file.clone() } else { t.name.clone() }).collect();
    let more = if targets.len() > 5 { format!(" ve {} test daha", targets.len() - 5) } else { String::new() };
    if dir.is_empty() || !script.is_file() {
        append_log(app, core, job_id, format!("Düşen {} test tabanda doğrulanmadı ve taban doğrulama betiği yok ({}); Claude'a \"tabanda doğrulanamadı\" notuyla gidecek.",
            targets.len(), script.display()));
        return Ok(summary);
    }
    update_job(app, core, job_id, "checking_local", format!("Düşen {} test taban dalda doğrulanıyor", targets.len()));
    append_log(app, core, job_id, format!("{}; Claude'a gitmeden düşen testler taban dalda bir kez doğrulanıyor: {}{}.",
        rules::baseline_note(&summary).unwrap_or_else(|| "taban sınıflandırması yapılamadı".into()), names.join(", "), more));
    let mut command = Command::new(platform::bash_program());
    claude::set_script_env(&mut command, config, &job.issue_id);
    command.arg(&script).arg(worktree).arg(format!("origin/{}", job.base_branch)).arg(&run.out_json)
        .current_dir(worktree).envs(rules::branded_env("BASE_BRANCH", &job.base_branch)).envs(rules::branded_env("ISSUE", &job.issue_id))
        .stdin(Stdio::null()).kill_on_drop(true);
    for (key, value) in rules::script_env(&config.workspace.node_bin_dir, None) { command.env(key, value); }
    for (key, value) in rules::check_limit_env(limits) { command.env(key, value); }
    let wait_s = rules::baseline_verify_timeout_s();
    let child = command.output();
    tokio::pin!(child);
    let output = tokio::select! {
        result = timeout(Duration::from_secs(wait_s), &mut child) => result,
        _ = async { while !cancel.load(Ordering::SeqCst) { sleep(Duration::from_millis(250)).await; } } =>
            return Err("Kontroller kullanıcı tarafından durduruldu.".into()),
    };
    let output = match output {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => { append_log(app, core, job_id, format!("Taban doğrulaması başlatılamadı ({}); eldeki sınıflandırma kullanılıyor.", error)); return Ok(summary); }
        Err(_) => { append_log(app, core, job_id, format!("Taban doğrulaması {} dk içinde bitmedi; eldeki sınıflandırma kullanılıyor.", wait_s / 60)); return Ok(summary); }
    };
    let combined = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    let _ = fs::write(run.dir.join("baseline.log"), &combined);
    let code = output.status.code().unwrap_or(-1);
    let fresh = fs::read(&run.out_json).ok().and_then(|data| serde_json::from_slice::<CheckSummary>(&data).ok());
    // Çıkış 2 (Docker yok, kilit alınamadı, taban commit'i yok) ya da altyapı hatalı özet: taban doğrulaması yapılamadı.
    // Dalın kontrol sonucu bundan etkilenmez: eldeki özet kalır (out.json'a geri yazılır), testler "tabanda
    // doğrulanamadı" notuyla Claude'a gider, tur koda dokunmazsa bir kez geçilir (`rules::unverified_only_repeat`).
    if rules::baseline_verify_infra(code, fresh.as_ref()) {
        append_log(app, core, job_id, format!("Taban doğrulaması altyapı yüzünden yapılamadı (çıkış {}); eldeki sınıflandırma kullanılıyor. {}",
            code, tail_chars(strip_ansi(&combined).trim(), 300)));
        if let Ok(data) = serde_json::to_vec_pretty(&summary) { let _ = fs::write(&run.out_json, data); }
        return Ok(summary);
    }
    let Some(mut fresh) = fresh else {
        append_log(app, core, job_id, format!("Taban doğrulamasının özeti okunamadı (çıkış {}); eldeki sınıflandırma kullanılıyor. {}",
            code, tail_chars(strip_ansi(&combined).trim(), 300)));
        return Ok(summary);
    };
    if fresh.finished_at.is_empty() { fresh.finished_at = Utc::now().to_rfc3339(); }
    snapshot_check_files(&mut fresh, &run.dir);
    let mut counts: Vec<(String, usize)> = Vec::new();
    for target in targets {
        let class = fresh.failed_tests.iter().find(|t| t.file == target.file && t.name == target.name)
            .map(|t| t.classification.clone()).unwrap_or_else(|| "listede yok".into());
        match counts.iter_mut().find(|(c, _)| *c == class) { Some((_, n)) => *n += 1, None => counts.push((class, 1)) }
    }
    append_log(app, core, job_id, format!("Taban doğrulaması bitti (çıkış {}): {}.", code,
        counts.iter().map(|(c, n)| format!("{} {}", n, c)).collect::<Vec<_>>().join(", ")));
    Ok(fresh)
}

async fn local_checks(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path, cancel: &AtomicBool) -> Result<CheckOutcome, String> {
    update_job(app, core, job_id, "checking_local", "CI eşdeğeri yerel kontroller koşuyor");
    if !config.check_script_path().trim().is_empty() { ensure_docker(app, core, job_id, config, &job.issue_id).await?; }
    let round = if job.ci_round > 0 { format!("ci-fix-{}", job.ci_round) } else { format!("local-{}", job.fix_round + 1) };
    let checks_root = core.data_dir.join("checks");
    let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let mut attempt = 0;
    let run = loop {
        let run = rules::check_run_paths(&checks_root, &job.issue_id, &stamp, attempt);
        if !run.dir.exists() || attempt >= 20 { break run; }
        attempt += 1;
    };
    fs::create_dir_all(&run.dir).map_err(|e| e.to_string())?;
    let out_json = run.out_json.clone();
    let log_path = run.log.clone();
    with_job(core, job_id, |job| job.checks_log = log_path.to_string_lossy().to_string());
    let scripted = !config.check_script_path().trim().is_empty();
    let limits = rules::check_limits(config.flow.check_timeout_minutes);
    let wait_s = if scripted { limits.total_s } else { config.flow.check_timeout_minutes * 60 };
    if scripted && limits.raised {
        append_log(app, core, job_id, format!("Kontrol süre sınırı {} dk yerine {} dk: backend ({} sn), contract-drift ve taban sınıflandırmasının kendi sınırları sığsın.",
            config.flow.check_timeout_minutes, limits.total_s / 60, limits.backend_cap_s));
    }

    let mut command = if config.check_script_path().trim().is_empty() {
        let mut c = Command::new(platform::sh_program());
        c.args(["-c", config.workspace.test_command.trim()]);
        c
    } else {
        let mut c = Command::new(platform::bash_program());
        c.arg(config.check_script_path().trim()).arg(worktree).arg(format!("origin/{}", job.base_branch)).arg(&out_json);
        c
    };
    // Önce temiz ortam: aşağıdaki işe özel değişkenler silinmesin.
    claude::set_script_env(&mut command, config, &job.issue_id);
    command.current_dir(worktree).envs(rules::branded_env("BASE_BRANCH", &job.base_branch)).envs(rules::branded_env("ISSUE", &job.issue_id))
        .stdin(Stdio::null()).kill_on_drop(true);
    for (key, value) in rules::script_env(&config.workspace.node_bin_dir, Some(config.flow.contract_drift_check)) { command.env(key, value); }
    if scripted { for (key, value) in rules::check_limit_env(&limits) { command.env(key, value); } }
    let child = command.output();
    tokio::pin!(child);
    let output = tokio::select! {
        result = timeout(Duration::from_secs(wait_s), &mut child) =>
            result.map_err(|_| format!("Kontroller {} dakika içinde tamamlanmadı.", wait_s / 60))?.map_err(|e| e.to_string())?,
        _ = async { while !cancel.load(Ordering::SeqCst) { sleep(Duration::from_millis(250)).await; } } =>
            return Err("Kontroller kullanıcı tarafından durduruldu.".into()),
    };
    let combined = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    let _ = fs::write(&log_path, &combined);
    let exit_code = output.status.code().unwrap_or(-1);
    let mut summary: CheckSummary = match fs::read(&out_json).ok().and_then(|data| serde_json::from_slice(&data).ok()) {
        Some(summary) => summary,
        None => {
            let tail = tail_chars(&strip_ansi(&combined), 1500);
            CheckSummary {
                ok: output.status.success(), ok_strict: output.status.success(),
                infra_error: exit_code == 2,
                infra_message: if exit_code == 2 { Some(tail.clone()) } else { None },
                steps: vec![CheckStep { name: if config.check_script_path().trim().is_empty() { "test_command".into() } else { "check.sh".into() },
                    ok: output.status.success(), duration_s: 0.0, summary: if output.status.success() { "geçti".into() } else { tail }, log_path: log_path.to_string_lossy().to_string(), ..Default::default() }],
                ..Default::default()
            }
        }
    };
    if summary.finished_at.is_empty() { summary.finished_at = Utc::now().to_rfc3339(); }
    snapshot_check_files(&mut summary, &run.dir);
    let targets = rules::baseline_verification_targets_profile(config.profile(), &summary);
    if scripted && !targets.is_empty() {
        summary = verify_on_base(app, core, job_id, job, config, worktree, &run, &limits, summary, &targets, cancel).await?;
    }
    if let Some(note) = rules::baseline_note(&summary) { append_log(app, core, job_id, format!("Uyarı: {}.", note)); }
    prune_run_files(&run.dir);
    with_job(core, job_id, |job| { job.metrics.checks_runs += 1; job.metrics.checks_s += summary.duration_s; });
    let outcome = check_outcome_profile(config.profile(), &summary);
    let step_text: Vec<String> = summary.steps.iter().map(|s| format!("{}={}", s.name, if s.ok { "ok" } else { "FAIL" })).collect();
    append_log(app, core, job_id, format!("Kontrol sonucu ({}): ok={} · {} · ilgili hata: {} · önceden düşen: {}", round, summary.ok, step_text.join(" "),
        match &outcome { CheckOutcome::Related(list) => list.len(), _ => 0 }, preexisting_failures(&summary).len()));
    for warning in &summary.warnings { append_log(app, core, job_id, format!("Uyarı: {}", warning)); }
    let diff_lines = summary.diff_lines;
    with_job(core, job_id, |job| {
        job.evidence.push(EvidenceRun { round: round.clone(), summary: summary.clone(), at: Utc::now().to_rfc3339() });
        if job.evidence.len() > 8 { job.evidence.drain(0..job.evidence.len() - 8); }
        job.checks = Some(summary);
        if diff_lines > 0 { job.diff_lines = diff_lines; }
    });
    publish(app, core);
    Ok(outcome)
}

/// İnceleme için tam diff: taban dala göre izlenen değişiklikler + henüz eklenmemiş yeni dosyaların içeriği.
/// Worktree dışına yazılır ki commit'e karışmasın.
/// Çalışma ağacının (izlenmeyen dosyalar dahil, .gitignore hariç) git ağaç özeti; geçici index ile, gerçek index'e dokunmaz.
/// Yerel kontrollerden sonraki adım: uygulama ya da benchmark değiştiyse önce benchmark ölçümü, sonra inceleme.
fn after_checks(config: &Config, job: &Job) -> Phase {
    let files = job.report.as_ref().map(|r| r.files.clone()).unwrap_or_default();
    if config.benchmark_enabled() && !checks_dir(config).is_empty() && bench_needed_profile(config.profile(), &files) { Phase::Bench } else { Phase::Review }
}

enum CheckGate { Fix, Push }

/// Belirsiz zamanlama yalnız başka ilgili hata için Claude turuna eşlik eder; push'ı her zaman durdurur.
/// Doğrulanamayan diğer testler mevcut istisna ayarına tabidir.
fn require_verified_checks(config: &Config, summary: Option<&CheckSummary>, accepted: &[String], gate: CheckGate) -> Result<(), String> {
    let timing = summary.and_then(|summary| match gate {
        CheckGate::Fix => match check_outcome_profile(config.profile(), summary) { CheckOutcome::UserReview(message) => Some(message), _ => None },
        CheckGate::Push => rules::uncertain_timing_stop_message(summary),
    });
    match timing.or_else(|| rules::unverified_stop_message(config.flow.allow_unverified_unchanged_tree, summary, accepted)) {
        Some(message) => Err(stop(stop_reason::UNVERIFIED_CHECKS, message)),
        None => Ok(()),
    }
}

/// Yalnız açık istisna ayarıyla tek seferlik geçiş; testler MR notuna ve onay ekranına yazılır.
fn accept_unverified(app: &AppHandle, core: &Core, job_id: &str, tree: Option<String>, keys: Vec<String>) {
    append_log(app, core, job_id, format!("Tabanda doğrulanamayan test Claude turundan sonra yine düştü ({}); işle ilgisi kanıtlanmadığı için kontrol bir kez geçilmiş sayıldı, MR notuna ve onay ekranına yazılacak.",
        keys.join(", ")));
    with_job(core, job_id, |job| { job.checks_tree = tree; job.unverified_accepted = keys; });
}

/// Ölçüm atlandıysa nedeni günlüğe yazılır.
fn after_checks_logged(app: &AppHandle, core: &Core, job_id: &str, config: &Config, job: &Job) -> Phase {
    let next = after_checks(config, job);
    let files = job.report.as_ref().map(|r| r.files.clone()).unwrap_or_default();
    if next == Phase::Review && bench_needed_profile(config.profile(), &files) {
        let why = if !config.benchmark_enabled() { "ayarlarda benchmark ölçümü kapalı" } else { "kontrol dizini tanımlı değil" };
        append_log(app, core, job_id, format!("Uyarı: uygulama kodu değişti ama benchmark ölçümü koşulmadı ({}); MR karne kanıtı eksik kalacak.", why));
    }
    next
}

/// `bench.sh`'yi koşar; çıkış kodunu döner, birleşik çıktı log dosyasına eklenir. Docker VM'inde aynı anda tek bench
/// yığını koşar (`bench.sh` kilidi): kilit doluysa (elle başlatılmış ölçüm, başka iş) dakikada bir yeniden denenir.
async fn run_bench_script(config: &Config, job: &Job, args: &[String], log_path: &Path, cancel: &AtomicBool) -> Result<i32, String> {
    let dir = checks_dir(config);
    let deadline = std::time::Instant::now() + Duration::from_secs(config.flow.bench_timeout_minutes.max(10) * 60);
    loop {
        let mut command = Command::new(platform::bash_program());
        command.arg(bench_script(config)?).args(args).current_dir(&dir).stdin(Stdio::null()).kill_on_drop(true);
        claude::set_script_env(&mut command, config, &job.issue_id);
        let child = command.output();
        tokio::pin!(child);
        let left = deadline.saturating_duration_since(std::time::Instant::now()).max(Duration::from_secs(60));
        let output = tokio::select! {
            result = timeout(left, &mut child) =>
                result.map_err(|_| format!("Benchmark ölçümü {} dakika içinde bitmedi.", config.flow.bench_timeout_minutes))?.map_err(|e| e.to_string())?,
            _ = async { while !cancel.load(Ordering::SeqCst) { sleep(Duration::from_millis(250)).await; } } =>
                return Err("Benchmark ölçümü kullanıcı tarafından durduruldu.".into()),
        };
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), stderr);
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(log_path) {
            use std::io::Write;
            let _ = writeln!(file, "$ bench.sh {}\n{}", args.join(" "), combined);
        }
        let code = output.status.code().unwrap_or(-1);
        if code == 3 && stderr.contains("başka bir koşuda kullanılıyor") && std::time::Instant::now() < deadline {
            for _ in 0..240 { check_cancel(cancel)?; sleep(Duration::from_millis(250)).await; }
            continue;
        }
        return Ok(code);
    }
}

/// İlerleme göstergesinin toplamı: taban ölçümü varsa onun vaka sayısı, yoksa en yeni bitmiş benchmark koşusununki.
fn bench_total(base_dir: &Path, runs: &Path) -> Option<usize> {
    let cases = |dir: &Path| fs::read(dir.join("results.json")).ok().and_then(|d| serde_json::from_slice::<Value>(&d).ok()).and_then(|v| rules::bench_case_total(&v));
    cases(base_dir).or_else(|| {
        let mut done: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(runs).ok()?.flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("-p1-") && e.path().join("results.json").exists())
            .filter_map(|e| Some((e.path().join("results.json").metadata().ok()?.modified().ok()?, e.path()))).collect();
        done.sort();
        done.last().and_then(|(_, path)| cases(path))
    })
}

/// Ölçüm sürerken dakikada bir `attempts.jsonl` satırları sayılıp iş mesajına yazılır ("Benchmark: taban 12/29 · dal 8/29").
/// Yalnız dosya okuma; gönderim `publish` kısıtıyla seyrekleşir.
async fn with_bench_progress<F: std::future::Future>(app: &AppHandle, core: &Core, job_id: &str, dirs: Vec<(&str, PathBuf)>, total: Option<usize>, work: F) -> F::Output {
    tokio::pin!(work);
    let mut last = String::new();
    loop {
        tokio::select! {
            output = &mut work => return output,
            _ = sleep(Duration::from_secs(60)) => {
                let parts: Vec<(&str, usize)> = dirs.iter().map(|(name, dir)| (*name, fs::read_to_string(dir.join("attempts.jsonl")).map(|t| rules::count_lines(&t)).unwrap_or(0))).collect();
                let message = rules::bench_progress_message(&parts, total);
                if message != last {
                    with_job(core, job_id, |j| j.message = message.clone());
                    publish(app, core);
                    last = message;
                }
            }
        }
    }
}

/// Benchmark önce/sonra: uygulama işin tabanından (origin/<taban> ile ortak ata) ve daldan ayrı derlenir, benchmark
/// istemcisi iki koşuda da daldan alınır (yeni vaka dalda eklenmiş olabilir). Taban ölçümü aynı taban + aynı istemcide
/// yeniden kullanılır. Sonuç işe yorum olarak yazılır.
async fn bench_phase(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path, tree: Option<String>, cancel: &AtomicBool) -> Result<BenchResult, String> {
    update_job(app, core, job_id, "benchmarking", format!("Benchmark ({}) önce/sonra ölçülüyor", config.benchmark_pack()));
    ensure_docker(app, core, job_id, config, &job.issue_id).await?;
    let dir = checks_dir(config);
    let _ = git(worktree, &["fetch", "--quiet", "origin", &job.base_branch]).await;
    let base_sha = git(worktree, &["merge-base", "HEAD", &format!("origin/{}", job.base_branch)]).await?.trim().to_string();
    let bench_dir = &config.profile().bench.as_ref().ok_or("Benchmark profile disabled")?.dir;
    let quoted_dir = format!("'{}'", bench_dir.replace('\'', "'\"'\"'"));
    let key_script = format!("{{ git diff {} -- {}; git ls-files --others --exclude-standard -z -- {} | xargs -0 cat 2>/dev/null; }} | git hash-object --stdin", base_sha, quoted_dir, quoted_dir);
    let bench_key = Command::new(platform::bash_program()).args(["-c", &key_script]).current_dir(worktree).output().await
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let parent = worktree.parent().ok_or("Worktree üst dizini yok.")?;
    let base_wt = parent.join(format!(".bench-base-{}", &base_sha[..base_sha.len().min(12)]));
    if !base_wt.exists() {
        git(worktree, &["worktree", "add", "--detach", &base_wt.to_string_lossy(), &base_sha]).await?;
    }
    let runs = Path::new(&dir).join("bench/runs");
    // Ölçüm modeli `bench.sh` varsayılanından (Slipway `--model` geçmiyor); model değişince eski tabanlar kullanılmaz.
    let model = bench_script(config).ok().and_then(|p| fs::read_to_string(p).ok()).and_then(|t| rules::bench_script_model(&t)).unwrap_or_default();
    let base_label = bench_base_label(&job.issue_id, &base_sha, &bench_key, &model);
    let legacy_label = rules::bench_base_label_legacy(&job.issue_id, &base_sha, &bench_key);
    let base_dir = runs.join(&base_label);
    let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let log_path = core.data_dir.join("checks").join(format!("{}-bench-{}.log", job.issue_id, stamp));
    let _ = fs::create_dir_all(core.data_dir.join("checks"));
    let wt = worktree.to_string_lossy().to_string();
    let pack = config.benchmark_pack().trim().to_string();
    // Aynı taban commit'i + aynı benchmark istemcisiyle başka işin taban ölçümü varsa kopyalanır (aksi hâlde aynı
    // tabanı paylaşan işler ayrı ayrı ~50 dk ölçüyordu).
    // Model özetsiz eski adlı klasör de (bu işin ya da başkasının) `meta.json` modeli aynıysa kullanılır.
    if !base_dir.join("results.json").exists() {
        let tail = |label: &str| label.splitn(2, "-p1-once-").nth(1).map(|s| format!("-p1-once-{}", s)).unwrap_or_default();
        let (suffix, legacy_suffix) = (tail(&base_label), tail(&legacy_label));
        let meta_model = |path: &Path| fs::read(path.join("meta.json")).ok().and_then(|d| serde_json::from_slice::<Value>(&d).ok())
            .and_then(|v| v["model"].as_str().map(str::to_string));
        let shared = fs::read_dir(&runs).ok().into_iter().flatten().flatten()
            .find(|e| { let name = e.file_name().to_string_lossy().to_string(); e.path().join("results.json").exists()
                && rules::bench_base_shareable(&name, &base_label, &suffix, &legacy_suffix, meta_model(&e.path()).as_deref(), &model) });
        if let Some(entry) = shared {
            let copied = Command::new("cp").args(["-R", &entry.path().to_string_lossy(), &base_dir.to_string_lossy()]).status().await.map(|s| s.success()).unwrap_or(false);
            if copied { append_log(app, core, job_id, format!("Benchmark taban ölçümü aynı tabanı ölçen işten alındı: {}", entry.file_name().to_string_lossy())); }
        }
    }
    let after_label = format!("{}-p1-sonra-{}", job.issue_id, stamp);
    let after_dir = runs.join(&after_label);
    let mut rc;
    if base_dir.join("results.json").exists() {
        append_log(app, core, job_id, format!("Benchmark taban ölçümü yeniden kullanılıyor: {}", base_label));
        append_log(app, core, job_id, format!("Benchmark dal ölçümü: {}", after_label));
        let args = vec!["--app".into(), wt.clone(), "--bench".into(), wt.clone(), "--label".into(), after_label.clone(),
            "--".into(), "--pack".into(), pack.clone(), "--baseline".into(), base_dir.to_string_lossy().to_string()];
        let total = bench_total(&base_dir, &runs);
        rc = with_bench_progress(app, core, job_id, vec![("dal", after_dir.clone())], total,
            run_bench_script(config, job, &args, &log_path, cancel)).await?;
    } else {
        // Taban ve dal ayrı yığınlarda aynı anda koşar (iş başı süre ~yarıya iner); karşılaştırma ikisi bitince yapılır.
        append_log(app, core, job_id, format!("Benchmark taban ({}) ve dal ({}) ölçümleri aynı anda koşuyor: {}", &base_sha[..8.min(base_sha.len())], after_label, log_path.display()));
        let base_args: Vec<String> = vec!["--app".into(), base_wt.to_string_lossy().to_string(), "--bench".into(), wt.clone(), "--label".into(), base_label.clone(),
            "--".into(), "--pack".into(), pack.clone()];
        let after_log = log_path.with_extension("dal.log");
        let after_args: Vec<String> = vec!["--app".into(), wt.clone(), "--bench".into(), wt.clone(), "--label".into(), after_label.clone(),
            "--project".into(), format!("{}-bench-dal", config.artifact_prefix()), "--backend-port".into(), "18001".into(), "--auth-port".into(), "18081".into(),
            "--".into(), "--pack".into(), pack.clone()];
        let total = bench_total(&base_dir, &runs);
        let (base_rc, after_rc) = with_bench_progress(app, core, job_id, vec![("taban", base_dir.clone()), ("dal", after_dir.clone())], total, async {
            tokio::join!(
                run_bench_script(config, job, &base_args, &log_path, cancel),
                run_bench_script(config, job, &after_args, &after_log, cancel))
        }).await;
        let (base_rc, after_rc) = (base_rc?, after_rc?);
        // `benchmark run` --baseline verilmeyince en son koşuyla kendiliğinden kıyaslar; oradan gelen "gerileme" (1)
        // taban ölçümünü geçersiz kılmaz (ör. 14 doğru/14 yanlış taban, çıkış 1 yüzünden silindi).
        if !matches!(base_rc, 0 | 1) || !base_dir.join("results.json").exists() {
            let _ = fs::remove_dir_all(&base_dir);
            return Ok(BenchResult { pack, base_sha, rc: if base_rc == 0 { 3 } else { base_rc.max(2) }, after_dir: log_path.to_string_lossy().to_string(), tree, finished_at: Utc::now().to_rfc3339(), ..Default::default() });
        }
        rc = if !matches!(after_rc, 0 | 1) || !after_dir.join("results.json").exists() { if after_rc == 0 { 3 } else { after_rc.max(2) } } else {
            let mut report = Command::new(platform::bash_program());
            claude::set_script_env(&mut report, config, &job.issue_id);
            let output = report.arg(bench_script(&config)?).args(["report", &after_dir.to_string_lossy(), &base_dir.to_string_lossy()])
                .current_dir(&dir).stdin(Stdio::null()).output().await.map_err(|e| e.to_string())?;
            if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&log_path) {
                use std::io::Write;
                let _ = writeln!(file, "$ bench.sh report\n{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            }
            output.status.code().unwrap_or(3)
        };
    }
    // Sağlayıcı/sunucu hatası (503 llm_connection vb.) alan tur ölçüm değildir; gerileme sayılıp Claude'a
    // düzeltme turu açılmaz, ölçüm altyapı hatası olarak durur ve yeniden koşulur (ör. 14 tur 503 aldı).
    let server_errors = fs::read_to_string(after_dir.join("attempts.jsonl")).unwrap_or_default().matches("\"server_error\"").count();
    if rc == 1 && server_errors > 0 {
        append_log(app, core, job_id, format!("Benchmark dal koşusunda {} sunucu/sağlayıcı hatası var; gerileme sayılmadı, ölçüm tekrarlanmalı.", server_errors));
        rc = 2;
    }
    let py = Path::new(&dir).join("bench/.venv/bin/python");
    let summary = Command::new(&py).arg(Path::new(&dir).join("bench/summary.py")).arg(&base_dir).arg(&after_dir).output().await
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let regression = bench_verdict(rc) == BenchVerdict::Regression;
    let result = BenchResult { pack, base_sha, base_dir: base_dir.to_string_lossy().to_string(),
        after_dir: if after_dir.exists() { after_dir.to_string_lossy().to_string() } else { log_path.to_string_lossy().to_string() },
        rc, regression, summary: tail_chars(&summary, 12000), tree, finished_at: Utc::now().to_rfc3339() };
    append_log(app, core, job_id, format!("Benchmark sonucu: çıkış {} ({})", rc, match bench_verdict(rc) {
        BenchVerdict::Pass => "gerileme yok", BenchVerdict::Regression => "gerileme var", BenchVerdict::Infra => "koşu tamamlanamadı" }));
    with_job(core, job_id, |j| {
        j.bench = Some(result.clone());
        j.approval_notes.retain(|n| !n.starts_with("Benchmark"));
        if regression { j.approval_notes.push("Benchmark: önceden doğru olan vaka bu dalda yanlış (ayrıntı MR'da ve iş günlüğünde).".into()); }
    });
    Ok(result)
}

/// Önceki geçerli ölçümün ağacından şimdiki ağaca yalnız ölçümü etkilemeyen yollar değiştiyse o yollar; aksi halde `None`.
/// Ağaç özetleri `worktree_tree`'nin yazdığı nesnelerdir, depoda durur; okunamazsa ölçüm tekrarlanır.
async fn bench_reusable_after(profile: &profile::ProjectProfile, worktree: &Path, bench: Option<&BenchResult>, tree: Option<&str>) -> Option<Vec<String>> {
    let bench = bench.filter(|b| bench_verdict(b.rc) != BenchVerdict::Infra)?;
    let (old, new) = (bench.tree.as_deref()?, tree?);
    let changed: Vec<String> = git(worktree, &["diff", "--name-only", old, new]).await.ok()?
        .lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    if changed.is_empty() || rules::bench_rerun_needed_profile(profile, &changed) { None } else { Some(changed) }
}

async fn worktree_tree(worktree: &Path) -> Option<String> {
    let index = std::env::temp_dir().join(format!("slipway-index-{}", uuid::Uuid::new_v4()));
    let env = vec![("GIT_INDEX_FILE".to_string(), index.to_string_lossy().to_string())];
    let tree = match git_env(worktree, &["read-tree", "HEAD"], &env).await {
        Ok(_) => match git_env(worktree, &["add", "-A"], &env).await {
            Ok(_) => git_env(worktree, &["write-tree"], &env).await.ok().map(|s| s.trim().to_string()),
            Err(_) => None,
        },
        Err(_) => None,
    };
    let _ = fs::remove_file(&index);
    tree
}

/// İncelemenin karşılaştırma noktası: dalın tabandan ayrıldığı commit. Taban ilerlemişse `origin/<taban>` ile
/// karşılaştırmak master'ın sonraki değişikliklerini ters yönde işe yazar (ör. 611 satırlık iş 10.200 satır göründü).
/// Taban birleştirmesi sürerken HEAD hâlâ eski uçtadır; merge-base eski ayrılma noktasını verir ve master'ın yeni
/// işleri diffe dolar (ör. 45 dosyalık iş 370 dosya, 22.800 satır göründü). O zaman birleştirilen uç esas alınır.
async fn review_base(worktree: &Path, base: &str) -> String {
    if git_ok(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await { return "MERGE_HEAD".to_string(); }
    let base_ref = format!("origin/{}", base);
    git(worktree, &["merge-base", &base_ref, "HEAD"]).await.map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or(base_ref)
}

async fn write_review_patch(config: &Config, issue: &Issue, round: u32, worktree: &Path, base: &str, untracked: &[String]) -> Result<String, String> {
    let dir = config.checks_work_dir().join("review");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let fork = review_base(worktree, base).await;
    let mut patch = git(worktree, &["diff", &fork]).await?;
    for file in untracked {
        match fs::read_to_string(worktree.join(file)) {
            Ok(content) => patch.push_str(&format!("\n### YENİ DOSYA (git'e henüz eklenmedi): {}\n{}\n", file, content)),
            Err(_) => patch.push_str(&format!("\n### YENİ DOSYA (metin değil, okunamadı): {}\n", file)),
        }
    }
    let path = dir.join(format!("{}-r{}.patch", issue.id, round));
    fs::write(&path, patch).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

async fn review(app: &AppHandle, core: &Core, job_id: &str, issue: &Issue, job: &Job, config: &Config, worktree: &Path, cancel: &AtomicBool) -> Result<Option<ReviewVerdict>, String> {
    if config.flow.max_review_rounds == 0 { with_job(core, job_id, |job| job.review_complete = false); return Ok(None); }
    let round = with_job(core, job_id, |job| { job.review_round += 1; job.review_round }).unwrap_or(1);
    update_job(app, core, job_id, "reviewing", format!("Bağımsız tamlık incelemesi (tur {}/{})", round, config.flow.max_review_rounds));
    with_job(core, job_id, |job| job.review_unread.clear());
    let fork = review_base(worktree, &job.base_branch).await;
    let diff_stat = git(worktree, &["diff", "--stat", &fork]).await.unwrap_or_default();
    let visual_out = config.checks_work_dir().join("visual").join(&issue.id).to_string_lossy().to_string();
    // İnceleyici dizini kendisi aramasın (ör. `ls` reddedildi, bir tur boşa gitti); var/yok burada söylenir.
    let visual = if Path::new(&visual_out).join("report.md").exists() { format!("`{}/report.md` (Read ile oku)", visual_out) }
        else { "bu işte görsel doğrulama raporu yok: görsel ortam bu makinede koşamadı ya da koşulmadı. Görsel kontrol CI'da yok ve yalnız uyarıdır; raporun yokluğunu `missing` maddesi yapma, gerekiyorsa `risks` içinde belirt".to_string() };
    let untracked: Vec<String> = git(worktree, &["ls-files", "--others", "--exclude-standard"]).await.unwrap_or_default()
        .lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).take(200).collect();
    let checks = job_copy(core, job_id).and_then(|j| j.checks);
    // İnceleyici `git diff`i koşamayınca değişikliği hiç görmeden "eksiksiz" dedi. Tam diff dosyaya yazılır, Read ile okunur.
    let mut changed: Vec<String> = git(worktree, &["diff", "--name-only", &fork]).await.unwrap_or_default()
        .lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    changed.extend(untracked.iter().cloned());
    let diff_path = write_review_patch(config, issue, round, worktree, &job.base_branch, &untracked).await?;
    let base_prompt = prompts::review_profile(config.profile(), issue, &job.base_branch, &tail_chars(&diff_stat, 3000), &diff_path, &visual, &untracked, &tail_chars(&prompts::checks_brief(checks.as_ref(), &config.profile().product), 4000), &rules::user_instructions(&job.logs),
        &job_copy(core, job_id).and_then(|j| current_bench(&j, config).cloned()).map(|b| bench_mr_lines(&b)).unwrap_or_else(|| "(bu işte ölçüm koşulmadı: uygulama/benchmark değişmedi ya da ölçüm kapalı)".into()),
        &job.report.as_ref().map(|r| r.criteria.clone()).unwrap_or_default());
    let mut prompt = base_prompt.clone();
    let mut attempt = 0;
    let verdict = loop {
        attempt += 1;
        let session = Uuid::new_v4().to_string();
        with_job(core, job_id, |job| job.review_session_ids.push(session.clone()));
        let mut run = ClaudeRun { label: format!("review-{}-{}", round, attempt), issue_id: issue.id.clone(), prompt: prompt.clone(),
            session: SessionMode::New(session), max_turns: (config.agent.max_turns / 2).max(40), timeout: Duration::from_secs(1200), tools: ToolProfile::ReadOnly, schema: Some(prompts::REVIEW_SCHEMA) };
        let first = run_agent((app, core, job_id), config, worktree, &mut run, cancel, |line| append_log(app, core, job_id, format!("[inceleme] {}", line))).await;
        let outcome = retry_transient(app, core, job_id, config, worktree, &mut run, cancel, first, OnTransient::NewSession,
            |line| append_log(app, core, job_id, line), |line| append_log(app, core, job_id, format!("[inceleme] {}", line)),
            |id| { with_job(core, job_id, |job| job.review_session_ids.push(id.to_string())); }).await;
        if let Ok(o) = &outcome { note_claude(core, job_id, o); }
        // Kullanım sınırında inceleme atlanmaz: iş sınırın kalkmasını bekler, inceleme aynı turdan yeniden koşar.
        if let Err(error) = &outcome {
            if rules::is_usage_limit_error(error) {
                with_job(core, job_id, |job| job.review_round = job.review_round.saturating_sub(1));
                return Err(error.clone());
            }
        }
        match outcome.and_then(|o| extract_review(o.structured.as_ref(), &o.text)) {
            Ok(mut verdict) => {
                let unread = rules::review_unread(&changed, &verdict.files_reviewed);
                if unread.is_empty() { break Ok(verdict); }
                if attempt < 2 && !cancel.load(Ordering::SeqCst) {
                    append_log(app, core, job_id, format!("İnceleme şu dosyaları okumadan bitti, yeni oturumla tekrar: {}", unread.join(", ")));
                    prompt = format!("{}\n\nÖNCEKİ İNCELEME şu dosyaların diff'ini okumadan bitti; bu sefer hepsini oku: {}", base_prompt, unread.join(", "));
                    continue;
                }
                let note = format!("Bağımsız inceleme şu dosyaların diff'ini okumadı: {}", unread.join(", "));
                with_job(core, job_id, |job| {
                    job.review_unread = unread.clone();
                    if let Some(r) = job.report.as_mut() { if !r.mr.notes.contains(&note) { r.mr.notes.push_str(&format!("\n- {}; bu dosyalar elle incelenmeli.", note)); } }
                });
                verdict.risks.push(note);
                break Ok(verdict);
            }
            Err(error) if attempt < 2 && !cancel.load(Ordering::SeqCst) => { append_log(app, core, job_id, format!("İnceleme sonuç vermedi, yeni oturumla tekrar: {}", error)); }
            Err(error) => break Err(error),
        }
    };
    let verdict = match verdict {
        Ok(verdict) => verdict,
        Err(error) => { append_log(app, core, job_id, format!("İnceleme tamamlanamadı (bağımsız tamlık kontrolü YOK, MR'da belirtilecek): {}", error)); with_job(core, job_id, |job| { job.review_complete = false; job.review_unread = changed.clone(); if let Some(r) = job.report.as_mut() { if !r.mr.notes.contains("Bağımsız tamlık incelemesi") { r.mr.notes.push_str("\n- Bağımsız tamlık incelemesi tamamlanamadı; eksik kontrolü elle yapılmalı."); } } }); return Ok(None); }
    };
    with_job(core, job_id, |job| { job.metrics.review_risks += verdict.risks.len() as u32; job.metrics.review_missing += verdict.missing.len() as u32; });
    for risk in &verdict.risks { append_log(app, core, job_id, format!("İnceleme riski: {}", risk)); }
    if verdict.complete || verdict.missing.is_empty() {
        append_log(app, core, job_id, "İnceleme: iş eksiksiz.".into());
        with_job(core, job_id, |job| { job.review_complete = true; job.review_risks = verdict.risks.clone(); });
        return Ok(None);
    }
    with_job(core, job_id, |job| job.review_complete = false);
    append_log(app, core, job_id, format!("İnceleme eksik buldu: {}", verdict.missing.join(" | ")));
    if round >= config.flow.max_review_rounds + 1 {
        return Err(stop(stop_reason::MAX_REVIEW_ROUNDS, format!("Tamlık incelemesi {} turdan sonra hâlâ eksik buluyor: {}", config.flow.max_review_rounds, verdict.missing.join(" | "))));
    }
    Ok(Some(verdict))
}

enum StageOutcome { Staged, NothingNew, Unlisted(Vec<String>, Vec<String>), MigrationClash(Vec<String>, Option<u32>), DecisionClash(Vec<String>, Option<u32>) }

/// Mıknatıs dosyaların işin tabanından (merge-base) bu yana satır değişikliği; izlenmeyen yeni dosyada satır sayısı.
/// Okunamayan dosya `None` döner (karar onu durdurur).
async fn magnet_line_counts(worktree: &Path, base_branch: &str, paths: &[String], untracked: &HashSet<String>) -> Vec<(String, Option<u32>)> {
    let fork = git(worktree, &["merge-base", &format!("origin/{}", base_branch), "HEAD"]).await.map(|s| s.trim().to_string()).unwrap_or_default();
    let mut args: Vec<&str> = vec!["diff", "--numstat", "--no-renames", &fork, "--"];
    for path in paths { args.push(path); }
    let counted = if fork.is_empty() { Vec::new() } else { rules::numstat_counts(&git(worktree, &args).await.unwrap_or_default()) };
    paths.iter().map(|path| {
        if let Some((_, lines)) = counted.iter().find(|(p, _)| p == path) { return (path.clone(), *lines); }
        let lines = if untracked.contains(path) { fs::read_to_string(worktree.join(path)).ok().map(|t| t.lines().count() as u32) } else { None };
        (path.clone(), lines)
    }).collect()
}

/// `auto_approve`: push ve MR onayı kullanıcıya sorulmadan verilebilir mi. Karar ve gerekçesi günlüğe yazılır; geçerse
/// MR notuna, geçmezse onay ekranına not düşer.
async fn auto_approve(app: &AppHandle, core: &Core, job_id: &str, config: &Config, worktree: &Path) -> bool {
    let Some(job) = job_copy(core, job_id) else { return false };
    let report = job.report.clone().unwrap_or_default();
    let committed: Vec<String> = git(worktree, &["diff", "--name-only", &format!("origin/{}...HEAD", job.base_branch)]).await
        .unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    // Karar: not düzeyindeki mıknatıslar (ör. settings.py, logging.py) otomatik onayı engellemez. Ekip bunları durak listesine
    // koymadı (neredeyse her iş bunlara dokunur), onay kapısı kapalıyken de iş durmadan geçerler; engel sayılsalar otomatik
    // onay pratikte hiç verilmezdi. Günlükte ve MR notunda adları geçer. Durak listesindekiler onayı engeller.
    let mut touched: Vec<String> = committed.iter().chain(report.magnet_files.iter())
        .filter(|p| report.magnet_files.contains(p) || is_magnet_stop(p, config.magnet_globs()) || rules::is_magnet_note_profile(config.profile(), p)).cloned().collect();
    touched.sort(); touched.dedup();
    let (note_magnets, magnet): (Vec<String>, Vec<String>) = touched.into_iter()
        .partition(|p| rules::is_magnet_note_profile(config.profile(), p) && !is_magnet_stop(p, config.magnet_globs()));
    // Rapor `files` o turun dosyalarıdır (CI düzeltme turu yalnız kendi dosyalarını yazar). Dal daha önce push edildiyse
    // karşılaştırma yalnız push edilmemiş farkla yapılır; ilk push'ta dalın tabana göre tüm farkı. Taban eşitleme
    // birleştirmesi bu farka tabanın dosyalarını da katar: uyuşmazlık çıkar, onaya düşer (güvenli yön).
    let pushed = git(worktree, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{}", job.branch)]).await.is_ok_and(|s| !s.trim().is_empty());
    let unpushed: Vec<String> = if pushed {
        git(worktree, &["diff", "--name-only", &format!("origin/{}", job.branch), "HEAD"]).await
            .unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
    } else { committed.clone() };
    // Stage satır sayısı yalnız o turun farkıdır; karar dalın tabana göre tüm farkına bakar (büyüğü alınır).
    let branch_lines: u32 = rules::numstat_counts(&git(worktree, &["diff", "--numstat", "--no-renames", &format!("origin/{}...HEAD", job.base_branch)]).await.unwrap_or_default())
        .iter().filter_map(|(_, lines)| *lines).sum();
    let diff_lines = branch_lines.max(job.diff_lines).max(job.checks.as_ref().map(|c| c.diff_lines).unwrap_or(0));
    let facts = rules::ApprovalFacts {
        checks_clean: job.checks.as_ref().is_some_and(|c| c.ok_strict && !c.infra_error),
        review_complete: job.review_complete,
        review_risks: job.review_risks.clone(),
        criteria: report.criteria.clone(),
        diff_lines,
        max_diff_lines: config.flow.max_diff_lines,
        migration: report.migration_added || job.checks.as_ref().is_some_and(|c| !c.migrations_added.is_empty())
            || committed.iter().any(|p| config.profile().is_migration(p)),
        magnet,
        report_mismatch: if committed.is_empty() || unpushed.is_empty() { vec!["commit farkı okunamadı".into()] } else { rules::report_mismatch(&unpushed, &report.files) },
        bench_regression: current_bench(&job, config).is_some_and(|b| b.regression),
    };
    match rules::auto_approve_decision_profile(config.profile(), &facts) {
        Ok(reason) => {
            let notes_part = if note_magnets.is_empty() { String::new() } else { format!(" Not düzeyinde mıknatıs dosya: {}.", note_magnets.join(", ")) };
            append_log(app, core, job_id, format!("Otomatik onay verildi: {}.{}", reason, notes_part));
            let product = &config.profile().product;
            let note = format!("Push ve MR onayı {product} otomatik onay kuralıyla verildi (kontroller temiz, inceleme eksiksiz, ölçütler karşılandı).{}", notes_part);
            let note = note.as_str();
            with_job(core, job_id, |j| {
                j.approval_notes.retain(|n| !n.starts_with("Otomatik onay yok"));
                if let Some(r) = j.report.as_mut() { if !r.mr.notes.contains(note) { r.mr.notes.push_str(&format!("\n- {}", note)); } }
            });
            true
        }
        Err(reasons) => {
            let line = format!("Otomatik onay yok: {}.", reasons.join("; "));
            append_log(app, core, job_id, line.clone());
            with_job(core, job_id, |j| { j.approval_notes.retain(|n| !n.starts_with("Otomatik onay yok")); j.approval_notes.push(line); });
            false
        }
    }
}

async fn stage(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path) -> Result<StageOutcome, String> {
    update_job(app, core, job_id, "staging", "İşe ait dosyalar seçiliyor");
    let report = job.report.clone().ok_or("Claude raporu yok; işi yeniden başlatın.")?;
    // Karar numarası işin başında boş olsa da iş sürerken master ya da başka dal alabilir.
    // Her stage'de, commit edilmiş kayıtlar dahil denetlenir; uzak dallar okunamazsa denetim atlanır (durdurmaz).
    if let Some((clashes, next)) = decision_clash(config.profile(), app, core, job_id, job, worktree).await {
        return Ok(StageOutcome::DecisionClash(clashes, next));
    }
    // -uall: yeni klasör tek satır (`dir/`) gelince içindeki dosyalar "bulunmayan" sayılıyordu.
    let raw = git(worktree, &["status", "--porcelain=v1", "-z", "--untracked-files=all"]).await?;
    let merging = git_ok(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await;
    let mut entries = parse_porcelain(&raw);
    let mut merge_side: Vec<String> = Vec::new();
    if merging {
        let own: HashSet<String> = git(worktree, &["diff", "--name-only", "MERGE_HEAD"]).await?.lines().map(str::to_string).collect();
        merge_side = rules::merge_side_unstaged(&entries, &own);
        entries = entries_owned_by_job(&entries, &own);
    }
    if entries.is_empty() && !merging {
        let ahead = git(worktree, &["rev-list", "--count", &format!("origin/{}..HEAD", job.base_branch)]).await.unwrap_or_default().trim().parse::<u32>().unwrap_or(0);
        if ahead > 0 {
            append_log(app, core, job_id, "Yeni değişiklik yok; mevcut commit(ler) kullanılacak.".into());
            return Ok(StageOutcome::NothingNew);
        }
        return Err("Çalışma ağacında değişiklik yok.".into());
    }
    let mut plan = staging_plan(&report.files, &entries);
    // Dalda zaten commit edilmiş dosyalar (ör. ikinci turda) rapor listesinde kalabilir; "eksik" sayılmaz.
    let committed: HashSet<String> = git(worktree, &["diff", "--name-only", &format!("origin/{}...HEAD", job.base_branch)]).await
        .unwrap_or_default().lines().map(str::to_string).collect();
    plan.missing.retain(|p| !committed.contains(p));
    // Hiç commit edilmemiş ve silinmiş dosya (ör. 109 → 110 yeniden adlandırması) stage edilecek bir şey değildir.
    let mut vanished: Vec<String> = Vec::new();
    for path in plan.missing.clone() {
        if !worktree.join(&path).exists() && !git_ok(worktree, &["cat-file", "-e", &format!("HEAD:{}", path)]).await { vanished.push(path); }
    }
    if !vanished.is_empty() {
        plan.missing.retain(|p| !vanished.contains(p));
        append_log(app, core, job_id, format!("Raporda olup hiç commit edilmemiş, silinmiş dosya yok sayıldı: {}", vanished.join(", ")));
    }
    if !plan.unlisted.is_empty() || !plan.missing.is_empty() {
        append_log(app, core, job_id, format!("Rapor uyuşmazlığı · listede olmayan: {} · bulunmayan: {}", plan.unlisted.join(", "), plan.missing.join(", ")));
        return Ok(StageOutcome::Unlisted(plan.unlisted, plan.missing));
    }
    if let Some(secret_path) = plan.to_stage.iter().find(|p| is_secret_file(p)) {
        return Err(stop(stop_reason::SECRET_FILES, format!("Gizli bilgi içerebilecek dosya: {}", secret_path)));
    }
    let migrations: Vec<String> = entries.iter().filter(|e| is_new_migration_profile(config.profile(), &e.path, &e.code)).map(|e| e.path.clone()).collect();
    let mut approval_notes: Vec<String> = Vec::new();
    let mut migration_flag_settled = false;
    if migrations.is_empty() && report.migration_added && !job.acknowledged.iter().any(|a| a == stop_reason::MIGRATION_ADDED) {
        let range = format!("origin/{}...HEAD", job.base_branch);
        let added = git(worktree, &["diff", "--name-only", "--diff-filter=A", &range, "--", config.profile().migration_dir().unwrap_or_default()]).await
            .map(|out| out.lines().map(|l| l.trim().to_string()).filter(|l| l.ends_with(".py")).collect::<Vec<_>>())
            .unwrap_or_default();
        let changed_now: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        match rules::migration_flag_without_new_file_profile(config.profile(), &added, &changed_now) {
            Ok(note) => { append_log(app, core, job_id, note); migration_flag_settled = true; }
            Err(reason) => return Err(stop(stop_reason::MIGRATION_ADDED, reason)),
        }
    }
    if !migration_flag_settled && (!migrations.is_empty() || report.migration_added) && !job.acknowledged.iter().any(|a| a == stop_reason::MIGRATION_ADDED) {
        // Numara tüm uzak dallara karşı denetlenir, onay kapısından bağımsız. Çakışmada Claude numarayı değiştirir
        // (ör. kapı kapalıyken denetim hiç koşmuyordu, genel durdurma çakışmayı söylemiyordu). Boşsa iş durmaz:
        // kapı açıkken onay ekranında, kapalıyken logda ve MR açıklamasında not olur. Uzak dallar okunamazsa durur.
        let taken = if migrations.is_empty() { None } else { migrations_elsewhere(config.profile(), worktree, &job.branch).await };
        match taken {
            Some(taken) => match rules::migration_review_profile(config.profile(), &migrations, &taken) {
                Ok(note) => { append_log(app, core, job_id, note.clone()); approval_notes.push(note); }
                Err(reason) => {
                    append_log(app, core, job_id, reason);
                    return Ok(StageOutcome::MigrationClash(rules::migration_clashes_profile(config.profile(), &migrations, &taken), rules::next_migration_number_profile(config.profile(), &taken)));
                }
            },
            None => return Err(stop(stop_reason::MIGRATION_ADDED, if migrations.is_empty() {
                "Claude migration eklediğini bildirdi ama yeni migration dosyası yok; mevcut bir migration değişmiş olabilir.".to_string()
            } else {
                format!("Yeni migration eklendi; uzak dallar okunamadığı için numara denetlenemedi: {}", migrations.join(", "))
            })),
        }
    }
    let magnet: Vec<String> = plan.to_stage.iter().filter(|p| is_magnet_stop(p, config.magnet_globs())).cloned().collect();
    if !magnet.is_empty() && !job.acknowledged.iter().any(|a| a == stop_reason::MAGNET_FILES) {
        if !config.flow.require_mr_approval {
            // Küçük ve MR notunda gerekçeli değişiklik işi durdurmaz (`magnet_small_ok`, varsayılan kapalı); not MR'a girer.
            let tolerated = if config.flow.magnet_small_ok {
                let untracked: HashSet<String> = entries.iter().filter(|e| e.code.contains('?')).map(|e| e.path.clone()).collect();
                let changes = magnet_line_counts(worktree, &job.base_branch, &magnet, &untracked).await;
                rules::magnet_tolerated(&changes, &job.claude_notes, &job.review_unread, config.flow.magnet_small_lines)
            } else { Err(String::new()) };
            match tolerated {
                Ok(note) => {
                    append_log(app, core, job_id, note.clone());
                    with_job(core, job_id, |job| if let Some(r) = job.report.as_mut() { if !r.mr.notes.contains(&note) { r.mr.notes.push_str(&format!("\n- {}", note)); } });
                }
                Err(reason) => return Err(stop(stop_reason::MAGNET_FILES, format!("Mıknatıs dosyaya dokunuldu (teknik lider alanı): {}{}",
                    magnet.join(", "), if reason.is_empty() { String::new() } else { format!(". Onaysız geçmedi: {}", reason) }))),
            }
        } else {
        // Onay kapısı açıkken ayrı durdurma yerine onay ekranında not (ör. 2 satırlık parametre geçişi işi durdurdu).
        let note = format!("Mıknatıs dosya (teknik lider alanı): {}. Gerekçe MR notunda; push'tan önce bakın.", magnet.join(", "));
        append_log(app, core, job_id, note.clone());
        approval_notes.push(note);
        }
    }
    // Notun eski hâli (geçilen testler değişti ya da sonraki kontrol temiz geçti) MR notundan çıkarılır.
    let unverified_note = (!job.unverified_accepted.is_empty()).then(|| rules::unverified_pass_note(&job.unverified_accepted));
    with_job(core, job_id, |job| if let Some(r) = job.report.as_mut() {
        r.mr.notes = rules::with_unverified_note(&r.mr.notes, unverified_note.as_deref());
    });
    if let Some(note) = unverified_note { approval_notes.push(note); }
    with_job(core, job_id, |job| job.approval_notes = approval_notes);
    let mut add_args: Vec<&str> = vec!["add", "-A", "--"];
    for path in plan.to_stage.iter().chain(merge_side.iter()) { add_args.push(path); }
    git(worktree, &add_args).await?;
    if !merge_side.is_empty() {
        append_log(app, core, job_id, format!("Birleştirmede taban haline döndürülen dosyalar da stage edildi: {}", merge_side.join(", ")));
    }
    // Kontroller çalışma ağacında koştu: commit'e girmeyen izlenen değişiklik kalırsa kontrol edilen ağaç ≠ commit.
    let leftover: Vec<String> = git(worktree, &["diff", "--name-only"]).await?.lines().map(str::to_string).filter(|l| !l.is_empty() && !rules::is_artifact(l)).collect();
    if !leftover.is_empty() {
        return Err(format!("Kontrol edilen ağaç commit'ten farklı olurdu; stage edilmemiş değişiklik kaldı: {}", leftover.join(", ")));
    }
    // Birleştirmede satır sayısı taban ucuna göre: yalnız işin kendi farkı.
    let numstat = if merging { git(worktree, &["diff", "--cached", "--numstat", "MERGE_HEAD"]).await? }
        else { git(worktree, &["diff", "--cached", "--numstat"]).await? };
    let diff_lines: u32 = numstat.lines().filter_map(|line| {
        let mut parts = line.split('\t');
        let added: u32 = parts.next()?.parse().unwrap_or(0);
        let removed: u32 = parts.next()?.parse().unwrap_or(0);
        Some(added + removed)
    }).sum();
    with_job(core, job_id, |job| job.diff_lines = diff_lines);
    if config.flow.max_diff_lines > 0 && diff_lines > config.flow.max_diff_lines {
        if config.flow.large_diff_stops && !job.acknowledged.iter().any(|a| a == stop_reason::DIFF_TOO_LARGE) {
            return Err(stop(stop_reason::DIFF_TOO_LARGE, format!("Diff {} satır; ekip sınırı {}.", diff_lines, config.flow.max_diff_lines)));
        }
        append_log(app, core, job_id, format!("Uyarı: diff {} satır, ekip sınırı {} aşıldı (MR notunda belirtilecek).", diff_lines, config.flow.max_diff_lines));
    }
    // Taban birleştirmesinde index tabandan gelen dosyaları da taşır; denetim yalnız bu dalın farkına (MERGE_HEAD'e göre)
    // bakar. Aksi hâlde taban daldaki dosya sonu boş satırı işi durduruyordu. Sorunlu satırlar stdout'tadır.
    let check_args: Vec<&str> = if git_ok(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await {
        vec!["diff", "--cached", "--check", "MERGE_HEAD"] } else { vec!["diff", "--cached", "--check"] };
    let check = Command::new("git").args(&check_args).current_dir(worktree).output().await.map_err(|e| e.to_string())?;
    if !check.status.success() {
        let detail: String = String::from_utf8_lossy(&check.stdout).lines().take(8).collect::<Vec<_>>().join(" | ");
        let error = format!("{} {}", detail, String::from_utf8_lossy(&check.stderr).trim());
        return Err(format!("Staged diff'te boşluk/çakışma işareti sorunu: {}", error.trim()));
    }
    append_log(app, core, job_id, format!("Stage edildi: {} dosya, {} satır{}", plan.to_stage.len(), diff_lines,
        if plan.ignored.is_empty() { String::new() } else { format!(" · yok sayılan artefakt: {}", plan.ignored.len()) }));
    Ok(StageOutcome::Staged)
}

fn commit_title_for(profile: &profile::ProjectProfile, job: &Job, issue: &Issue) -> String {
    let report = job.report.clone().unwrap_or_default();
    if commit_title_valid_profile(profile, &report.commit_title, &issue.id) { report.commit_title.trim().to_string() }
    else { fallback_commit_title_profile(profile, issue, &scope_guess_profile(profile, &report.files)) }
}

async fn commit(app: &AppHandle, core: &Core, job_id: &str, issue: &Issue, job: &Job, config: &Config, worktree: &Path) -> Result<(), String> {
    update_job(app, core, job_id, "committing", "Değişiklikler commit ediliyor");
    let merging = git_ok(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await;
    let staged = !git_ok(worktree, &["diff", "--cached", "--quiet"]).await;
    if !staged && !merging { return Err("Commit'lenecek değişiklik yok.".into()); }
    let report = job.report.clone().unwrap_or_default();
    let message = if merging {
        format!("Merge origin/{} into {}\n\nÇakışmalar çözüldü. Refs {}.", job.base_branch, job.branch, issue.id)
    } else {
        commit_message_profile(config.profile(), &report, issue, &scope_guess_profile(config.profile(), &report.files), job.ci_round)
    };
    git_commit(worktree, &message, config).await?;
    let sha = git(worktree, &["rev-parse", "HEAD"]).await?.trim().to_string();
    append_log(app, core, job_id, format!("Commit: {} · {}", &sha[..sha.len().min(8)], message.lines().next().unwrap_or("")));
    Ok(())
}

/// Geri gönderilen işte taban dal ilerlemişse Claude çalışmadan önce dala alınır (ör. talimat başka MR'daki migration'a
/// bağlanmayı istiyordu; taban commit'ten sonra alındığı için yerel kontroller onu bulamayacaktı). Commit edilmemiş
/// değişiklik stash'e alınır (adı ve SHA'sıyla; stash yığını worktree'lerle ortak), taban alınır, değişiklik geri
/// uygulanır. Çakışan dosyalar işaretleriyle çalışma ağacında kalır, index temizlenir; Claude'a nota eklenir.
async fn rework_base_sync(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path) -> Result<Option<String>, String> {
    git(worktree, &["fetch", "--quiet", "origin", &job.base_branch]).await?;
    let base_ref = format!("origin/{}", job.base_branch);
    if git_ok(worktree, &["merge-base", "--is-ancestor", &base_ref, "HEAD"]).await { return Ok(None); }
    if git_ok(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await { return Ok(None); }
    update_job(app, core, job_id, "syncing_base", "Claude'dan önce taban dal alınıyor");
    let dirty = !git(worktree, &["status", "--porcelain"]).await?.trim().is_empty();
    let tag = format!("slipway-rework-{}-{}", job.issue_id, Utc::now().timestamp());
    let mut stash_sha: Option<String> = None;
    if dirty {
        // `git add -N` işaretli dosya varken stash alınamıyor ("not uptodate"); işaret kaldırılır, içerik izlenmeyen dosya olarak kalır.
        let status = git(worktree, &["status", "--porcelain"]).await?;
        let intent: Vec<&str> = intent_to_add_paths(&status);
        if !intent.is_empty() { let mut args = vec!["reset", "-q", "--"]; args.extend(intent); git(worktree, &args).await?; }
        git(worktree, &["stash", "push", "-u", "-m", &tag]).await?;
        let list = git(worktree, &["stash", "list", "--format=%H %gs"]).await?;
        stash_sha = list.lines().find(|l| l.ends_with(&tag)).and_then(|l| l.split(' ').next()).map(str::to_string);
        if stash_sha.is_none() { return Err(stop(stop_reason::MERGE_CONFLICT, format!("Stash kaydı bulunamadı ({}); değişiklik `git stash list` içinde.", tag))); }
    }
    let env = author_env(config);
    let merged = git_env(worktree, &["merge", "--no-edit", &base_ref], &env).await;
    if let Err(error) = merged {
        // Temiz ağaçta çakışan birleştirme yarıda bırakılır: işaretli dosyaları Claude çözer, commit() MERGE_HEAD'i
        // görüp birleştirme commit'i atar. Eskiden her çakışmada durulurdu; "çakışmayı çöz" talimatı hiç Claude'a
        // ulaşamıyordu.
        if stash_sha.is_none() {
            let conflicted: Vec<String> = git(worktree, &["diff", "--name-only", "--diff-filter=U"]).await.unwrap_or_default()
                .lines().map(str::to_string).filter(|l| !l.is_empty()).collect();
            if !conflicted.is_empty() {
                let note = rules::rework_base_note(&job.base_branch, &conflicted, &config.profile().product);
                append_log(app, core, job_id, note.trim().to_string());
                return Ok(Some(note));
            }
        }
        let _ = git(worktree, &["merge", "--abort"]).await;
        if let Some(sha) = &stash_sha { let _ = git(worktree, &["stash", "apply", sha]).await; drop_stash(worktree, &tag).await; }
        return Err(stop(stop_reason::MERGE_CONFLICT, format!("Geri göndermeden önce taban dal alınamadı: {}", error)));
    }
    let mut conflicted: Vec<String> = Vec::new();
    if let Some(sha) = &stash_sha {
        if git(worktree, &["stash", "apply", sha]).await.is_err() {
            conflicted = git(worktree, &["diff", "--name-only", "--diff-filter=U"]).await.unwrap_or_default()
                .lines().map(str::to_string).filter(|l| !l.is_empty()).collect();
            if conflicted.is_empty() {
                return Err(stop(stop_reason::MERGE_CONFLICT, format!("Taban alındı ama değişiklik geri uygulanamadı; stash {} ({}) duruyor.", tag, sha)));
            }
        }
        let _ = git(worktree, &["reset", "-q"]).await;
        drop_stash(worktree, &tag).await;
    }
    let note = rules::rework_base_note(&job.base_branch, &conflicted, &config.profile().product);
    append_log(app, core, job_id, note.trim().to_string());
    Ok(Some(note))
}

/// Stash'i adıyla bulup siler; sıra numarası başka worktree'lerin stash'leriyle kayabileceği için her seferinde aranır.
async fn drop_stash(worktree: &Path, tag: &str) {
    if let Ok(list) = git(worktree, &["stash", "list", "--format=%gd %gs"]).await {
        if let Some(name) = list.lines().find(|l| l.ends_with(tag)).and_then(|l| l.split(' ').next()) {
            let _ = git(worktree, &["stash", "drop", "-q", name]).await;
        }
    }
}

/// İşin uzak dalını `origin/<dal>` ref'ine getirir. Klon tek dal izlediği için düz `fetch origin <dal>` yalnız
/// FETCH_HEAD'i günceller, `origin/<dal>` son push'taki hâlinde kalır; refspec açıkça verilir.
/// Dal uzakta yoksa `Ok(false)`.
async fn fetch_branch(worktree: &Path, branch: &str) -> Result<bool, String> {
    if !git_ok(worktree, &["ls-remote", "--exit-code", "--heads", "origin", branch]).await { return Ok(false); }
    git(worktree, &["fetch", "--quiet", "origin", &format!("+refs/heads/{0}:refs/remotes/origin/{0}", branch)]).await?;
    Ok(true)
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Adopted { Nothing, FastForwarded, Merged }

/// Başkasının işin uzak dalına attığı commit'leri alır (ör. taban dal elle dala birleştirildiyse; aksi hâlde eski
/// pipeline'a göre CI düzeltmesi açılıyor, push non-fast-forward reddediliyordu). Yerel uzak dalın atasıysa ileri
/// sarılır; ayrıştıysa uzak dal birleştirilir (çakışırsa durulur); ağaç temiz değilse durulur. `when` günlük içindir.
async fn adopt_remote_branch(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path, when: &str) -> Result<Adopted, String> {
    if !fetch_branch(worktree, &job.branch).await? { return Ok(Adopted::Nothing); }
    let remote = format!("origin/{}", job.branch);
    let remote_in_head = git_ok(worktree, &["merge-base", "--is-ancestor", &remote, "HEAD"]).await;
    if remote_in_head { return Ok(Adopted::Nothing); }
    let head_in_remote = git_ok(worktree, &["merge-base", "--is-ancestor", "HEAD", &remote]).await;
    let merging = git_ok(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await;
    let clean = !merging && git(worktree, &["status", "--porcelain", "--untracked-files=no"]).await.map(|s| s.trim().is_empty()).unwrap_or(false);
    let remote_head = git(worktree, &["rev-parse", "--short", &remote]).await.unwrap_or_default().trim().to_string();
    match rules::remote_branch_action(remote_in_head, head_in_remote, clean) {
        RemoteAction::Nothing => Ok(Adopted::Nothing),
        RemoteAction::StopDirty => Err(stop(stop_reason::MERGE_CONFLICT, format!(
            "Uzak dalda ({}) başkasının yeni commit'i var ({}), ama worktree'de commit edilmemiş değişiklik var; uzak dal alınamadı. Değişiklikleri commit edip ya da geri alıp yeniden deneyin.", remote, remote_head))),
        RemoteAction::FastForward => {
            git(worktree, &["merge", "--ff-only", &remote]).await?;
            append_log(app, core, job_id, format!("{}: uzak dalda başkasının commit'i vardı; worktree {} ucuna ileri sarıldı.", when, remote_head));
            // Yeni uç yeni pipeline demektir: önceki uçtaki okuma hataları taşınmaz.
            reset_ci_read_failures(core, job_id);
            Ok(Adopted::FastForwarded)
        }
        RemoteAction::Merge => match git_env(worktree, &["merge", "--no-edit", &remote], &author_env(config)).await {
            Ok(_) => {
                append_log(app, core, job_id, format!("{}: uzak dalda başkasının commit'i vardı ({}), yerel commit'lerle ayrışmıştı; uzak dal birleştirildi.", when, remote_head));
                reset_ci_read_failures(core, job_id);
                Ok(Adopted::Merged)
            }
            Err(error) => {
                let conflicted: Vec<String> = git(worktree, &["diff", "--name-only", "--diff-filter=U"]).await.unwrap_or_default()
                    .lines().map(str::to_string).filter(|l| !l.is_empty()).collect();
                let _ = git(worktree, &["merge", "--abort"]).await;
                Err(stop(stop_reason::MERGE_CONFLICT, if conflicted.is_empty() {
                    format!("Uzak dal ({}, {}) yerel dalla birleştirilemedi: {}", remote, remote_head, error)
                } else {
                    format!("Uzak dalda başkasının commit'leri var ({}) ve yerel commit'lerle çakışıyor: {}. Elle birleştirilmeli.", remote_head, conflicted.join(", "))
                }))
            }
        },
    }
}

/// İşin karar kayıtlarından numarası başka dalda alınmış olanlar ve sıradaki boş numara. Uzak dallar okunamazsa `None`.
async fn decision_clash(profile: &profile::ProjectProfile, app: &AppHandle, core: &Core, job_id: &str, job: &Job, worktree: &Path) -> Option<(Vec<String>, Option<u32>)> {
    let dir = profile.decision_dir()?;
    let decisions = job_decisions(profile, worktree, &job.base_branch).await;
    if decisions.is_empty() { return None; }
    let taken = remote_dir_paths(worktree, Some(&job.branch), dir).await?;
    let clashes = rules::decision_clashes_profile(profile, &decisions, &taken);
    if clashes.is_empty() { return None; }
    let next = rules::next_decision_number_profile(profile, &taken);
    append_log(app, core, job_id, format!("Karar kaydı numarası başka dalda da alınmış: {}{}", clashes.join(", "),
        next.map(|n| format!("; sıradaki boş numara D-{:03}", n)).unwrap_or_default()));
    Some((clashes, next))
}

async fn sync_base(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path) -> Result<Option<Vec<String>>, String> {
    update_job(app, core, job_id, "syncing_base", "Taban dal ile eşitleniyor");
    git(worktree, &["fetch", "origin", &job.base_branch]).await?;
    let base_ref = format!("origin/{}", job.base_branch);
    // Uzak dala başkası commit attıysa önce o alınır; yoksa eşitleme eski uçta yapılır ve push reddedilir
    // (uzak daldaki commit yokken taban çakışması çözülmeye başlanıyordu). Ayrışmışsa artık durmadan birleştirilir.
    let pushed = git_ok(worktree, &["ls-remote", "--exit-code", "--heads", "origin", &job.branch]).await;
    if pushed { adopt_remote_branch(app, core, job_id, job, config, worktree, "Taban eşitlemesi").await?; }
    if git_ok(worktree, &["merge-base", "--is-ancestor", &base_ref, "HEAD"]).await { return Ok(None); }
    // Açık MR yeşil ve çakışmasızsa taban yalnız ilerledi diye alınmaz; birleşim commit'i yeni pipeline koşturur.
    // İlk push öncesi (dal uzakta yok) eşitleme her zamanki gibi: yerel kontroller güncel tabanda koşar.
    if pushed && config.flow.base_sync_on_conflict_only {
        if let Some(iid) = job.mr_iid {
            // GitLab uzaktaki eski başa bakar; push edilecek yerel HEAD güncel tabanla ayrıca denetlenir.
            let local_conflict = local_merge_conflict(worktree, &base_ref).await;
            let mr = match core.host(config) { Ok(host) => host.change(iid).await.ok(), Err(_) => None };
            if !rules::change_base_merge_needed(true, mr.as_ref(), local_conflict) {
                append_log(app, core, job_id, format!("Taban dal ilerlemiş ama MR !{} pipeline'ı yeşil, yerel commit tabanla çakışmıyor ve GitLab çakışma göstermiyor; taban alınmadı.", iid));
                return Ok(None);
            }
            if local_conflict == Some(true) { append_log(app, core, job_id, "Yerel commit güncel tabanla çakışıyor; push'tan önce taban alınıyor.".into()); }
        }
    }
    let env = author_env(config);
    if !pushed {
        match git_env(worktree, &["rebase", &base_ref], &env).await {
            Ok(_) => { append_log(app, core, job_id, format!("Dal {} üzerine yeniden tabanlandı.", base_ref)); return Ok(None); }
            Err(error) => {
                let _ = git(worktree, &["rebase", "--abort"]).await;
                append_log(app, core, job_id, format!("Rebase olmadı, merge denenecek: {}", error));
            }
        }
    }
    match git_env(worktree, &["merge", "--no-edit", &base_ref], &env).await {
        Ok(_) => { append_log(app, core, job_id, format!("{} dala birleştirildi.", base_ref)); Ok(None) }
        Err(error) => {
            let conflicted: Vec<String> = git(worktree, &["diff", "--name-only", "--diff-filter=U"]).await.unwrap_or_default()
                .lines().map(str::to_string).filter(|l| !l.is_empty()).collect();
            if conflicted.is_empty() {
                let _ = git(worktree, &["merge", "--abort"]).await;
                return Err(stop(stop_reason::MERGE_CONFLICT, format!("Taban dal ile birleştirilemedi: {}", error)));
            }
            append_log(app, core, job_id, format!("Çakışma: {}", conflicted.join(", ")));
            Ok(Some(conflicted))
        }
    }
}

/// Yerel HEAD `base_ref` ile çakışmadan birleşir mi (`git merge-tree --write-tree --quiet`, çalışma ağacına dokunmaz).
/// Komut beklenmedik biçimde düşerse `None` (karar temkinli tarafa düşer).
async fn local_merge_conflict(worktree: &Path, base_ref: &str) -> Option<bool> {
    let mut command = Command::new("git");
    command.arg("-C").arg(worktree).args(["merge-tree", "--write-tree", "--quiet", base_ref, "HEAD"]).env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null()).kill_on_drop(true);
    let output = timeout(Duration::from_secs(120), command.output()).await.ok()?.ok()?;
    rules::merge_tree_conflict(output.status.code())
}

async fn push(app: &AppHandle, core: &Core, job_id: &str, job: &Job, worktree: &Path) -> Result<(), String> {
    let host_label = core.config.lock().unwrap().host.kind.label();
    update_job(app, core, job_id, "pushing", format!("Branch {}'a gönderiliyor", host_label));
    git(worktree, &["push", "-u", "origin", &job.branch]).await?;
    let sha = git(worktree, &["rev-parse", "HEAD"]).await?.trim().to_string();
    record_push(core, job_id, &sha);
    append_log(app, core, job_id, format!("Push edildi: {}", &sha[..sha.len().min(8)]));
    Ok(())
}

/// MR'a, YouTrack'e ve incelemeye yazılabilecek ölçüm: ayar açık ve ölçülen ağaç son geçen kontrolün ağacıyla aynı.
/// Eski ölçüm işte kayıtlı kalıyor; benchmark kapatılınca eski ağacın yarım sonucu MR
/// açıklamasına ve YouTrack yorumuna yazılmamalı.
fn current_bench<'a>(job: &'a Job, config: &Config) -> Option<&'a BenchResult> {
    job.bench.as_ref().filter(|b| rules::bench_is_current(config.benchmark_enabled(), b.tree.as_deref(), job.checks_tree.as_deref()))
}

fn current_description(job: &Job, issue: &Issue, config: &Config) -> String {
    let report = job.report.clone().unwrap_or_default();
    let magnet: Vec<String> = report.files.iter().filter(|p| is_magnet_stop(p, config.magnet_globs())).cloned()
        .chain(report.files.iter().filter(|p| rules::is_magnet_note_profile(config.profile(), p)).cloned())
        .chain(report.magnet_files.iter().cloned()).collect::<HashSet<_>>().into_iter().collect();
    let migrations: Vec<String> = report.files.iter().filter(|p| config.profile().is_migration(p)).cloned().collect();
    let description = mr_description_profile(config.profile(), issue, &report, &job.evidence, &job.base_branch, job.diff_lines, &magnet, &migrations, config.flow.max_diff_lines);
    match current_bench(job, config) {
        Some(bench) => description.replacen("## Test kanıtı\n\n", &format!("## Test kanıtı\n\n{}\n", bench_mr_lines(bench)), 1),
        None => description,
    }
}

/// MR açıklamasını işin güncel raporundan yeniden üretir; GitLab'a son yazılandan farklıysa gönderir.
async fn sync_mr_description(app: &AppHandle, core: &Core, job_id: &str, gl: &dyn CodeHost, iid: u64, config: &Config) {
    // Rapor yoksa üretilen metin boş bölümlerle gerçek açıklamanın üzerine yazardı.
    let Some(job) = job_copy(core, job_id).filter(|j| j.report.is_some()) else { return };
    let description = current_description(&job, &issue_for_job(core, &job, config), config);
    if !rules::mr_description_changed(&job.mr_description_sent, &description) { return; }
    match gl.update_change_description(iid, &description).await {
        Ok(()) => {
            with_job(core, job_id, |job| job.mr_description_sent = description.clone());
            append_log(app, core, job_id, format!("{} açıklaması güncel raporla yenilendi.", gl.kind().change_label(iid)));
        }
        Err(error) => fail_soft(app, core, job_id, "MR açıklaması", Err::<(), String>(error.to_string())),
    }
}

async fn create_mr(app: &AppHandle, core: &Core, job_id: &str, issue: &Issue, config: &Config) -> Result<(), String> {
    update_job(app, core, job_id, "creating_mr", format!("{} açılıyor", config.host.kind.change_title()));
    let job = job_copy(core, job_id).ok_or("Çalışma kaydı kayboldu.")?;
    let gl = core.host(config)?;
    let title = commit_title_for(config.profile(), &job, issue);
    let description = current_description(&job, issue, config);
    // Açık MR araması okumadır: geçici hatada (ağ, gövde çözülemedi, 5xx) `CI_READ_FAILURE_LIMIT` kez denenir.
    let mut attempt = 0;
    let open = loop {
        attempt += 1;
        match gl.find_open_change(&job.branch).await {
            Err(error) if attempt < rules::CI_READ_FAILURE_LIMIT && error.kind == HostErrorKind::Transient => {
                append_log(app, core, job_id, format!("Açık MR aranamadı, tekrar denenecek ({}/{}): {}", attempt, rules::CI_READ_FAILURE_LIMIT, error));
                sleep(Duration::from_secs(10)).await;
            }
            other => break other?,
        }
    };
    let change = match open {
        Some(existing) => {
            let written = gl.update_change_description(existing.number, &description).await;
            if written.is_ok() { with_job(core, job_id, |job| job.mr_description_sent = description.clone()); }
            fail_soft(app, core, job_id, "Açık MR'ın açıklaması", written.map_err(String::from));
            existing
        }
        None => {
            let created = gl.create_change(NewChange {
                source_branch: &job.branch, target_branch: &job.base_branch, title: &title, description: &description,
                reviewer_ids: &config.host.reviewers, assignee_ids: &config.host.assignees,
                remove_source_branch: config.host.delete_source_branch, squash: config.host.squash,
            }).await?;
            with_job(core, job_id, |job| job.mr_description_sent = description.clone());
            created
        }
    };
    let (iid, url) = (change.number, change.url);
    with_job(core, job_id, |job| { job.mr_iid = Some(iid); job.mr_url = Some(url.clone()); });
    let kind = gl.kind();
    append_log(app, core, job_id, format!("{} açıldı: {} {}", kind.change_abbr(), kind.change_ref(iid), url));
    publish(app, core);
    fail_soft(app, core, job_id, "YouTrack MR yorumu", tracker_comment(core, config, &issue.id, &format!("{} açıldı: {}", kind.change_title(), url)).await);
    if let Some(bench) = job_copy(core, job_id).and_then(|j| current_bench(&j, config).cloned()) {
        fail_soft(app, core, job_id, "YouTrack benchmark yorumu", tracker_comment(core, config, &issue.id, &bench_comment(&bench, &url, &config.profile().product)).await);
    }
    Ok(())
}

/// Yeşil pipeline sonrası MR taban dalla çakışıyor mu. GitLab birleştirilebilirliği ayrıca hesaplar
/// (`checking`/`unchecked`); en çok ~1 dk beklenir, karar çıkmazsa çakışma yok sayılır (sonraki eşitleme yakalar).
async fn mr_conflict_after_green(core: &Core, config: &Config, job: &Job) -> bool {
    let (Some(iid), Ok(gl)) = (job.mr_iid, core.host(config)) else { return false };
    for _ in 0..6 {
        let Ok(mr) = gl.change(iid).await else { return false };
        if rules::change_conflicts(&mr) { return true; }
        if mr.mergeable != Mergeable::Checking { return false; }
        sleep(Duration::from_secs(10)).await;
    }
    false
}

/// CI'da düşen engelleyici job'ların testleri taban dalda da düşüyor mu: taban dalın son bitmiş pipeline'ındaki düşen
/// job loglarıyla ve yerel kontrolün "önceden düşen" listesiyle kıyaslanır. Hepsi tabanda da düşüyorsa MR notu metni.
/// Okuma hatasında ya da test adı çıkmayan job'da `None` (düzeltme turu her zamanki gibi açılır).
async fn ci_failures_on_base(gl: &dyn CodeHost, job: &Job, blocking: &[FailedJob]) -> Option<String> {
    let mut ours: Vec<(String, Vec<String>)> = Vec::new();
    for failed in blocking.iter().take(5) {
        let trace = gl.job_log(failed.id, 40_000).await.ok()?;
        ours.push((failed.name.clone(), rules::ci_failed_tests(&trace)));
    }
    if ours.iter().any(|(_, tests)| tests.is_empty()) { return None; }
    let mut on_base = rules::preexisting_test_ids(job.checks.as_ref());
    let mut base_pipeline: Option<u64> = None;
    if let Some(latest) = gl.branch_checks(&job.base_branch).await.ok().and_then(|list| rules::latest_finished_check(&list)) {
        if check_status_class(&latest.status) == PipelineClass::Failed {
            let (base_blocking, _) = persisted_failed_jobs(&gl.check_jobs(latest.id).await.ok()?);
            for failed in base_blocking.iter().take(5) {
                if let Ok(trace) = gl.job_log(failed.id, 40_000).await { on_base.extend(rules::ci_failed_tests(&trace)); }
            }
            base_pipeline = Some(latest.id);
        }
    }
    if !rules::ci_failures_preexisting(&ours, &on_base) { return None; }
    let tests: Vec<String> = ours.iter().flat_map(|(_, t)| t.iter().cloned()).take(8).collect();
    Some(format!("CI'da düşen testler taban dalda da düşüyor ({}): {}. Bu işe ait değil; CI düzeltme turu açılmadı.",
        base_pipeline.map(|id| format!("{} pipeline #{}", job.base_branch, id)).unwrap_or_else(|| "yerel kontrolde önceden düşen".into()),
        tests.join(", ")))
}

/// MR'da düşen engelleyici job'lar taban dalın son bitmiş pipeline'ında da düşüyor mu (`rules::base_broken_jobs`).
/// Okuma hatasında ya da 5'ten çok düşen job'da `None`: her zamanki yol (yeniden koşu, düzeltme turu) sürer.
async fn ci_base_broken(gl: &dyn CodeHost, job: &Job, blocking: &[FailedJob], product: &str) -> Option<BaseBroken> {
    if blocking.is_empty() || blocking.len() > 5 { return None; }
    let latest = gl.branch_checks(&job.base_branch).await.ok().and_then(|list| rules::latest_finished_check(&list))?;
    if check_status_class(&latest.status) != PipelineClass::Failed { return None; }
    let (base_blocking, _) = persisted_failed_jobs(&gl.check_jobs(latest.id).await.ok()?);
    // Önce adlar: tabanda düşmeyen job varsa log okumaya gerek yok.
    if !blocking.iter().all(|f| base_blocking.iter().any(|b| b.name == f.name)) { return None; }
    let mut ours = Vec::new();
    for failed in blocking {
        let trace = gl.job_log(failed.id, 40_000).await.ok()?;
        ours.push((failed.name.clone(), rules::ci_failed_tests(&trace)));
    }
    let mut base = Vec::new();
    for failed in base_blocking.iter().filter(|b| blocking.iter().any(|f| f.name == b.name)).take(5) {
        let trace = gl.job_log(failed.id, 40_000).await.ok()?;
        base.push((failed.name.clone(), rules::ci_failed_tests(&trace)));
    }
    let jobs = rules::base_broken_jobs(&ours, &base)?;
    Some(BaseBroken { note: rules::base_broken_note(&job.base_branch, latest.id, &jobs, product), jobs, base_pipeline: latest.id, since: Utc::now().to_rfc3339() })
}

/// `failure_reason`'ı boş gelen düşen job'ların log kuyrukları (altyapı sınıflandırması için); sebebi dolu job'a dokunulmaz.
async fn failure_traces(gl: &dyn CodeHost, blocking: &[FailedJob]) -> Vec<(u64, String)> {
    let mut traces = Vec::new();
    for job in blocking.iter().filter(|j| j.failure_reason.trim().is_empty()).take(5) {
        if let Ok(tail) = gl.job_log(job.id, 3000).await { traces.push((job.id, tail)); }
    }
    traces
}

/// Düşen job'ları tek tek yeniden koşturur; her birinin sonucu (`rules::JobRetry`). Karar `rules::ci_retry_next`'te.
async fn retry_failed_jobs(app: &AppHandle, core: &Core, job_id: &str, gl: &dyn CodeHost, blocking: &[FailedJob]) -> Vec<rules::JobRetry> {
    let mut attempts = Vec::new();
    if !gl.capabilities().can_retry_single_job { return attempts; }
    for job in blocking {
        if core.host_job_retry_no_permission.load(Ordering::SeqCst) { break; }
        let result = gl.retry_job(job.id).await;
        let denial = match &result.attempt { rules::JobRetry::NoPermission { .. } => Some(result.permission_sticky), _ => None };
        attempts.push(result.attempt);
        if let Some(sticky) = denial {
            // Oturum boyu yalnız GitLab kapsam eksikliğini açıkça bildirdiyse hatırlanır; düz 401/403 yalnız bu çağrıyı etkiler.
            if sticky && !core.host_job_retry_no_permission.swap(true, Ordering::SeqCst) {
                append_log(app, core, job_id, match gl.kind() {
                    HostKind::GitLab => "GitLab token'ı job yeniden koşturamıyor; bundan sonra tam pipeline açılacak.".into(),
                    HostKind::GitHub => "GitHub belirteci job yeniden koşturamıyor; bundan sonra düşen koşunun job'ları birlikte yeniden çalıştırılacak.".into(),
                });
            }
            break;
        }
    }
    attempts
}

/// Pipeline'ı izler. `None` = yeşil/bitti; `Some(..)` = düşen job'lar ve logları (CI düzeltme turu).
async fn watch_pipeline(app: &AppHandle, core: &Core, job_id: &str, job: &Job, config: &Config, worktree: &Path, cancel: &AtomicBool)
    -> Result<Option<(PipelineInfo, Vec<(FailedJob, String)>)>, String> {
    let iid = job.mr_iid.ok_or("MR numarası yok.")?;
    let gl = core.host(config)?;
    let mut sha = git(worktree, &["rev-parse", "HEAD"]).await?.trim().to_string();
    // Açıklama her izlemede güncel rapordan yeniden üretilir; son yazılandan farklıysa GitLab'a gönderilir. Eskiden
    // yalnız CI düzeltme turunda yazılıyordu: inceleme, kullanıcı talimatı ya da taban eşitlemesi turlarından sonraki
    // push'larda MR ilk açılıştaki metinle kalıyordu (görsel doğrulama raporu elle yazılmak zorunda kaldı).
    sync_mr_description(app, core, job_id, &*gl, iid, config).await;
    update_job(app, core, job_id, "watching_ci", "Pipeline bekleniyor");
    let started = std::time::Instant::now();
    let appear_deadline = Duration::from_secs(5 * 60);
    let overall = Duration::from_secs(config.flow.pipeline_wait_minutes * 60);
    let mut current: Option<PipelineInfo> = None;
    // Koşan pipeline'ın kimliği ve koşmaya başladığını gördüğümüz an; kuyruk beklemesi sayılmaz.
    let mut running_since: Option<(u64, std::time::Instant)> = None;
    let mut last_look = false;
    // Altyapı yeniden koşusunda koşan yeni job'lar ve ait oldukları commit; başka commit izlenince geçersiz.
    let mut retry_watch: Option<(String, rules::RetryWatch)> = None;
    // İzleyicinin kendi okuma hata dizisi başlamadan önceki sayaç (`note_watch_read`).
    let mut read_streak: Option<u32> = None;
    loop {
        check_cancel(cancel)?;
        if rules::pipeline_wait_exceeded(running_since.map(|(_, at)| at.elapsed()), started.elapsed(), overall) {
            // Durmadan önce son bir kez bakılır: pipeline bu arada düştüyse düzeltme turu açılsın.
            if last_look {
                let which = current.as_ref().map(|c| format!("#{} ", c.id)).unwrap_or_default();
                return Err(stop(stop_reason::PIPELINE_TIMEOUT, format!("Pipeline {}{} dakikadır koşuyor ya da bekliyor.", which, config.flow.pipeline_wait_minutes)));
            }
            last_look = true;
        }
        // MR birleşti ya da kapandıysa pipeline'ın anlamı kalmadı (aksi hâlde eski pipeline izlenmeye devam eder ve
        // kırılınca birleşmiş MR için düzeltme turu açılırdı).
        if let Ok(mr) = gl.change(iid).await {
            match mr.state {
                CrState::Merged => {
                    append_log(app, core, job_id, "MR birleştirildi; pipeline izlemesi bırakıldı.".into());
                    return Ok(None);
                }
                CrState::Closed => return Err(stop(stop_reason::ERROR, "MR kapatıldı; pipeline izlemesi bırakıldı.")),
                // Push'tan sonra master'a çakışan MR girdi; Slipway birleştirilemeyecek commit'in pipeline'ını
                // sonuna kadar bekliyordu. Çakışma görülünce sonucu beklenmez, çağıran taban eşitlemesine döner.
                _ if rules::change_conflicts_at_head(&mr, &sha) => {
                    let which = current.as_ref().map(|c| format!(" (pipeline #{} {})", c.id, c.status)).unwrap_or_default();
                    append_log(app, core, job_id, format!("MR taban dalla çakıştı{}; pipeline sonucu beklenmeden taban eşitlemesine dönülüyor.", which));
                    return Ok(None);
                }
                _ => {}
            }
            // Esas olan MR'ın güncel başının pipeline'ı (dala başkası commit attıysa yerel commit'in eski pipeline'ı
            // yanıltır). Baş yerelin atasıysa GitLab push'u henüz işlememiştir.
            if let Some(head) = mr.head_sha.as_deref().filter(|h| !h.is_empty() && *h != sha) {
                let stale = git_ok(worktree, &["merge-base", "--is-ancestor", head, &sha]).await;
                let target = rules::watch_target_sha(&sha, Some(head), stale);
                if target != sha {
                    append_log(app, core, job_id, format!("MR'ın başı {} commit'ine geçti (başkası push etti); o commit'in pipeline'ı izleniyor.", &target[..target.len().min(8)]));
                    sha = target;
                    current = None;
                    running_since = None;
                }
            }
        }
        let list = match gl.change_checks(iid).await {
            Ok(list) => list,
            Err(error) => {
                // Yetki reddi beklemekle geçmez: sonsuz denemeyip sonunda PIPELINE_TIMEOUT vermek yerine hemen durulur.
                if let Some(stop_error) = watch_list_host_stop(&error) { return Err(stop_error); }
                append_log(app, core, job_id, format!("Pipeline listesi alınamadı, tekrar denenecek: {}", error));
                for _ in 0..120 { if cancel.load(Ordering::SeqCst) { break; } sleep(Duration::from_millis(250)).await; }
                continue;
            }
        };
        let mut picked = pick_check(&list, &sha);
        if picked.is_none() {
            // MR'ın başı başka bir sha'ya geçmiş olabilir (ör. GitLab tarafında rebase)
            if let Ok(mr) = gl.change(iid).await {
                if let Some(head_sha) = mr.diff_head_sha.as_deref() {
                    // Push'tan hemen sonra GitLab MR başını henüz güncellememiş olabilir: baş, push edilen commit'in
                    // atasıysa eskidir, ona geçilmez (ör. eski #747 "success" sayıldı, yeni #757 kırık kaldı).
                    let stale = git_ok(worktree, &["merge-base", "--is-ancestor", head_sha, &sha]).await;
                    if head_sha != sha && !stale { sha = head_sha.to_string(); picked = pick_check(&list, &sha); }
                }
                if picked.is_none() { if let Some(p) = mr.head_check.clone() { if p.sha.as_deref().unwrap_or_default() == sha { picked = Some(p); } } }
            }
        }
        match picked {
            None => {
                // Daha önce görülen pipeline geçici olarak listede yoksa (API dalgalanması) beklemeye devam et.
                if current.is_none() && started.elapsed() > appear_deadline {
                    append_log(app, core, job_id, "Pipeline oluşmadı; CI yalnız değişen yollarda koşar. İş tamam sayılıyor.".into());
                    return Ok(None);
                }
            }
            Some(mut run) => {
                if let Ok(Some(fresh)) = gl.check(run.id).await { run = fresh; }
                let class = check_status_class(&run.status);
                let info = PipelineInfo::from(run);
                let changed = current.as_ref().map(|c| c.id != info.id || c.status != info.status).unwrap_or(true);
                // Kuyruktaki yeni pipeline (yeniden koşu) eskisinin koşma süresini devralmaz.
                running_since = rules::running_since_next(running_since, info.id, class, std::time::Instant::now());
                with_job(core, job_id, |job| { job.ci_status = Some(info.status.clone()); job.pipeline = Some(info.clone()); });
                if changed { update_job(app, core, job_id, "watching_ci", format!("Pipeline #{} {}", info.id, info.status)); }
                current = Some(info.clone());
                match class {
                    PipelineClass::Success | PipelineClass::Skipped | PipelineClass::Manual => {
                        append_log(app, core, job_id, format!("Pipeline #{} {}.", info.id, info.status));
                        return Ok(None);
                    }
                    PipelineClass::Canceled => {
                        // daha yeni bir pipeline varsa onu izle
                        let newer = list.iter().filter(|p| p.id > info.id).max_by_key(|p| p.id);
                        match newer {
                            Some(p) => { sha = p.sha.clone().unwrap_or_default(); }
                            None => return Err(format!("Pipeline #{} iptal edildi: {}", info.id, info.web_url)),
                        }
                    }
                    PipelineClass::Failed => {
                        // Job listesinin gövdesi çözülemedi ("error decoding response body") ve
                        // `?` işi stop_reason "error" ile durdurdu. Okuma hatası artık CI okuma sayacına işlenir.
                        let jobs = match gl.check_jobs(info.id).await {
                            Ok(jobs) => { watch_read_ok(core, job_id, &mut read_streak); jobs }
                            Err(error) => {
                                let what = format!("Pipeline #{} job listesi okunamadı", info.id);
                                let count = note_watch_host_read(core, job_id, &what, &error, &mut read_streak)?;
                                append_log(app, core, job_id, format!("{}, izlemeye devam ediliyor ({}/{}): {}", what, count, rules::CI_READ_FAILURE_LIMIT, error));
                                for _ in 0..120 { if cancel.load(Ordering::SeqCst) { break; } sleep(Duration::from_millis(250)).await; }
                                continue;
                            }
                        };
                        let (blocking, tolerated) = persisted_failed_jobs(&jobs);
                        let watch = retry_watch.as_ref().filter(|(s, _)| *s == info.sha).map(|(_, w)| w);
                        if rules::retry_checks_not_settled(&jobs, watch, blocking.is_empty()) {
                            for _ in 0..120 { if cancel.load(Ordering::SeqCst) { break; } sleep(Duration::from_millis(250)).await; }
                            continue;
                        }
                        if blocking.is_empty() {
                            append_log(app, core, job_id, format!("Pipeline #{} yalnız allow_failure job'larında düştü ({}); yeşil sayılıyor.", info.id,
                                tolerated.iter().map(|j| j.name.clone()).collect::<Vec<_>>().join(", ")));
                            return Ok(None);
                        }
                        // Düşen pipeline MR'ın güncel başına ait değilse düzeltilmez; yeni başın pipeline'ı beklenir.
                        if let Ok(mr) = gl.change(iid).await {
                            if !rules::pipeline_is_current(&info.sha, mr.head_sha.as_deref()) {
                                append_log(app, core, job_id, format!("Pipeline #{} düştü ama MR'ın başı artık başka commit; düzeltme açılmadı, güncel baş bekleniyor.", info.id));
                                current = None;
                                for _ in 0..120 { if cancel.load(Ordering::SeqCst) { break; } sleep(Duration::from_millis(250)).await; }
                                continue;
                            }
                        }
                        let retried = job_copy(core, job_id).map(|j| j.ci_retried_shas.iter().filter(|s| **s == info.sha).count()).unwrap_or(1);
                        // Altyapı düşüşü (runner, zamanlayıcı, süre sınırı): taban denetiminden önce yalnız düşen job'lar bir kez
                        // yeniden koşar. `script_failure` yeniden koşturulmaz; aşağıdaki taban denetimine ve düzeltme turuna gider.
                        if config.flow.ci_retry_infra_only {
                            let all_infra = rules::ci_failures_all_infra(&blocking, &failure_traces(&*gl, &blocking).await);
                            let reasons = blocking.iter().map(|j| format!("{} {}", j.name, if j.failure_reason.is_empty() { "?" } else { &j.failure_reason })).collect::<Vec<_>>().join(", ");
                            if rules::ci_retry_on_failure(true, all_infra, retried) {
                                let attempts = retry_failed_jobs(app, core, job_id, &*gl, &blocking).await;
                                let errors = attempts.iter().filter_map(|a| match a {
                                    rules::JobRetry::NoPermission { old, error } | rules::JobRetry::Rejected { old, error } | rules::JobRetry::Unknown { old, error } => Some(format!("job {}: {}", old, error)),
                                    _ => None,
                                }).collect::<Vec<_>>().join("; ");
                                // Tek job koşturamayan sağlayıcıda (ya da yetki yoksa) tam pipeline yolu kullanılır.
                                let next = if core.host_job_retry_no_permission.load(Ordering::SeqCst) || !gl.capabilities().can_retry_single_job {
                                    rules::RetryNext::RerunPipeline
                                } else { rules::ci_retry_next(&attempts) };
                                let retrying = match next {
                                    rules::RetryNext::Watch(new_ids) => {
                                        append_log(app, core, job_id, format!("Pipeline #{} altyapı yüzünden düştü ({}); yalnız düşen job'lar yeniden koşuyor (yeni job {}{}).",
                                            info.id, reasons, if new_ids.is_empty() { "bilinmiyor".to_string() } else { new_ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ") },
                                            if errors.is_empty() { String::new() } else { format!("; koşturulamayan: {}", errors) }));
                                        update_job(app, core, job_id, "watching_ci", format!("Pipeline #{} düşen job'ları yeniden koşuyor", info.id));
                                        retry_watch = Some((info.sha.clone(), rules::RetryWatch {
                                            new_ids, retried: blocking.iter().map(|j| (j.name.clone(), j.id)).collect() }));
                                        true
                                    }
                                    // Job yetkisi yoksa ya da bütün denemeler reddedildiyse MR için yeni pipeline.
                                    rules::RetryNext::RerunPipeline => match gl.create_change_check(iid).await {
                                        Ok(new_run) => {
                                            let new_id = new_run.id;
                                            append_log(app, core, job_id, format!("Pipeline #{} altyapı yüzünden düştü ({}); job yeniden koşturulamadı ({}), pipeline #{} başlatıldı.", info.id, reasons, errors, new_id));
                                            true
                                        }
                                        Err(CheckCreateError::NoPermission { status, body }) => {
                                            let mut failed = info.clone(); failed.failed_jobs = blocking.clone();
                                            with_job(core, job_id, |j| j.pipeline = Some(failed));
                                            return Err(stop(stop_reason::INFRA_ERROR, providers::check_rerun_denied_message(config.host.kind, status, &body, &info.web_url)));
                                        }
                                        Err(second) => {
                                            append_log(app, core, job_id, format!("Pipeline #{} altyapı yüzünden düştü ama yeniden koşturulamadı ({}; {}).", info.id, errors, second));
                                            false
                                        }
                                    },
                                    rules::RetryNext::Nothing => false,
                                };
                                if retrying {
                                    // Hak yalnız koşu başladıysa (ya da başlamış olabilirse) harcanır.
                                    with_job(core, job_id, |job| { job.ci_retried_shas.push(info.sha.clone()); clear_ci_read_failures(job); });
                                    // Aynı pipeline yeniden koşar: önceki koşma süresi bekleme sınırına sayılmaz.
                                    current = None;
                                    running_since = None;
                                    for _ in 0..120 { if cancel.load(Ordering::SeqCst) { break; } sleep(Duration::from_millis(250)).await; }
                                    continue;
                                }
                            }
                            // Altyapı düşüşü yeniden koşudan sonra da sürüyor (ya da koşturulamadı): Claude bunu düzeltemez, iş durur.
                            if all_infra {
                                let mut failed = info.clone(); failed.failed_jobs = blocking.clone();
                                with_job(core, job_id, |j| j.pipeline = Some(failed));
                                return Err(stop(stop_reason::INFRA_ERROR, format!("Pipeline #{} altyapı yüzünden düştü ve bu commit için yeniden koşu hakkı kullanıldı ya da koşturulamadı: {}. CI düzeltme turu açılmadı. Runner düzelince \"Kaldığı yerden devam et\" (ya da --retry) bu commit için bir yeniden koşu hakkı daha verir. Pipeline: {}",
                                    info.id, reasons, info.web_url)));
                            }
                            append_log(app, core, job_id, format!("Pipeline #{} kod hatasıyla düştü ({}); yeniden koşturulmadı.", info.id, reasons));
                        }
                        // Düşen job'ların hepsi taban dalın son pipeline'ında da düşüyorsa (test olmayan job dahil, ör.
                        // contract-drift) yeniden koşu ve Claude turu açılmaz; iş tabanın düzelmesini bekler.
                        if let Some(broken) = ci_base_broken(&*gl, job, &blocking, &config.profile().product).await {
                            append_log(app, core, job_id, broken.note.clone());
                            with_job(core, job_id, |j| {
                                if let Some(r) = j.report.as_mut() { if !r.mr.notes.contains(&broken.note) { r.mr.notes.push_str(&format!("\n- {}", broken.note)); } }
                                let mut failed = info.clone(); failed.failed_jobs = blocking.clone(); j.pipeline = Some(failed);
                                j.base_broken = Some(broken.clone());
                            });
                            sync_mr_description(app, core, job_id, &*gl, iid, config).await;
                            return Err(stop(stop_reason::BASE_BROKEN, format!("Taban dal kırık ({} pipeline #{}: {}); düzelince Slipway dalı eşitleyip sürecek.",
                                job.base_branch, broken.base_pipeline, broken.jobs.join(", "))));
                        }
                        // Düşen testlerin hepsi taban dalda da düşüyorsa iş bunu düzeltmez.
                        if let Some(note) = ci_failures_on_base(&*gl, job, &blocking).await {
                            append_log(app, core, job_id, note.clone());
                            with_job(core, job_id, |j| {
                                if let Some(r) = j.report.as_mut() { if !r.mr.notes.contains(&note) { r.mr.notes.push_str(&format!("\n- {}", note)); } }
                                let mut failed = info.clone(); failed.failed_jobs = blocking.clone(); j.pipeline = Some(failed);
                            });
                            sync_mr_description(app, core, job_id, &*gl, iid, config).await;
                            return Ok(None);
                        }
                        // Ayar kapalıysa eski davranış: aynı commit için ilk kırılmada bütün pipeline bir kez yeniden koşar.
                        if !config.flow.ci_retry_infra_only && rules::ci_retry_on_failure(false, false, retried) {
                            match gl.create_change_check(iid).await {
                                Ok(new_run) => {
                                    let new_id = new_run.id;
                                    with_job(core, job_id, |job| { job.ci_retried_shas.push(info.sha.clone()); clear_ci_read_failures(job); });
                                    append_log(app, core, job_id, format!("Pipeline #{} düştü ({}); kararsız test olabilir, aynı commit için pipeline #{} başlatıldı.", info.id,
                                        blocking.iter().map(|j| j.name.clone()).collect::<Vec<_>>().join(", "), new_id));
                                    update_job(app, core, job_id, "watching_ci", format!("Pipeline #{} yeniden koşuyor", new_id));
                                    current = None;
                                    for _ in 0..120 { if cancel.load(Ordering::SeqCst) { break; } sleep(Duration::from_millis(250)).await; }
                                    continue;
                                }
                                Err(CheckCreateError::NoPermission { status, body }) => match rules::pipeline_rerun_denied(config.flow.ci_retry_infra_only) {
                                    rules::PipelineDenied::Stop => return Err(stop(stop_reason::INFRA_ERROR,
                                        providers::check_rerun_denied_message(config.host.kind, status, &body, &info.web_url))),
                                    // Hak harcanır: "Kaldığı yerden devam et" aynı 403'e yeniden çarpmaz.
                                    rules::PipelineDenied::FixRound => {
                                        with_job(core, job_id, |job| job.ci_retried_shas.push(info.sha.clone()));
                                        append_log(app, core, job_id, format!("Pipeline yeniden başlatılamadı (yetki yok), CI düzeltme turuna geçiliyor. {} yanıtı: {} {}", config.host.kind.label(),
                                            status, body.trim().chars().take(200).collect::<String>()));
                                    }
                                },
                                Err(error) => append_log(app, core, job_id, format!("Pipeline yeniden başlatılamadı, CI düzeltme turuna geçiliyor: {}", error)),
                            }
                        }
                        let traces = ci_fix_traces(&*gl, &blocking).await;
                        let mut info_with_jobs = info.clone();
                        info_with_jobs.failed_jobs = blocking.clone();
                        with_job(core, job_id, |job| job.pipeline = Some(info_with_jobs.clone()));
                        append_log(app, core, job_id, format!("Pipeline #{} düştü: {}", info.id, blocking.iter().map(|j| j.name.clone()).collect::<Vec<_>>().join(", ")));
                        return Ok(Some((info_with_jobs, traces)));
                    }
                    PipelineClass::Pending | PipelineClass::Running => {}
                }
            }
        }
        for _ in 0..120 {
            if cancel.load(Ordering::SeqCst) { break; }
            sleep(Duration::from_millis(250)).await;
        }
    }
}

// ── Arka plan nöbeti ──────────────────────────────────────────────────────

/// Sıfırlanma saati gelen `waiting_limit` işleri yeniden sıraya alır. Hata yine sınırsa iş yeni saatle tekrar bekler.
fn resume_due_limits(app: &AppHandle, core: &Arc<Core>) {
    // Açılışta ayarlar/token'lar hazır olmadan başlarsa koşu `needs_attention` ile biterdi; hazır olana dek beklenir.
    if !{ let cfg = core.config.lock().unwrap(); ready(&cfg, core) } { return; }
    let now = Utc::now();
    let due: Vec<String> = core.jobs.lock().unwrap().iter()
        .filter(|j| j.status == WAITING_LIMIT && rules::usage_limit_due(j.retry_at.as_deref(), now)).map(|j| j.id.clone()).collect();
    for job_id in due {
        with_job(core, &job_id, |j| j.logs.push("Kullanım sınırı beklemesi bitti; iş kaldığı yerden sürdürülüyor.".into()));
        if let Err(error) = retry_job_with(app, core, &job_id, None, true) {
            // Sürekli denenmesin: 30 dk sonraya ertelenir.
            with_job(core, &job_id, |j| { j.retry_at = Some((Utc::now() + chrono::Duration::minutes(30)).to_rfc3339()); j.logs.push(format!("Yeniden deneme başlatılamadı: {}", error)); });
            publish(app, core);
        }
    }
}

/// En az bir iş akıştayken uyku engeli açık tutulur, iş kalmayınca kapatılır (`platform::SleepGuard`: macOS'ta
/// `caffeinate -i -w <uygulama pid>`, Linux'ta systemd-inhibit, Windows'ta SetThreadExecutionState). Slipway kapanınca
/// (çökse de) engel kendiliğinden biter. Aksi hâlde işler gece uykuda duruyordu.
fn keep_awake_tick(core: &Core) {
    let want = core.config.lock().unwrap().flow.keep_awake && rules::keeps_awake(&core.jobs.lock().unwrap(), Utc::now());
    let mut slot = core.sleep_guard.lock().unwrap();
    if let Some(guard) = slot.as_mut() {
        if guard.alive() && want { return; }
        if let Some(guard) = slot.take() { guard.stop(); }
    }
    if !want { return; }
    match platform::SleepGuard::start() {
        Ok(guard) => *slot = Some(guard),
        Err(error) => {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::SeqCst) { eprintln!("Uyku engeli başlatılamadı: {}", error); }
        }
    }
}

// ── Uygulama ──────────────────────────────────────────────────────────────

/// Açılış bayrakları (`--rework`, `--close`, `--approve`, `--after`, `--start`, `--retry`) ve `auto_resume`. Açılış
/// temizliği ve token okuması bittikten sonra arka planda koşar (eskiden setup içinde, ana iş parçacığındaydı).
/// Dönen: `--after` bağımlılıkları ve ilk eşitlemeden sonra başlatılacak `--start` işleri.
fn apply_cli_flags(handle: &AppHandle, core: &Arc<Core>, args: &[String], auto_resume: &[String]) -> (Vec<(String, String)>, Vec<String>) {
    // `--rework ABC-123 "talimat"` (tekrarlanabilir): açılışta işleri talimatla Claude'a geri gönder.
    for position in args.iter().enumerate().filter(|(_, arg)| arg.as_str() == "--rework").map(|(i, _)| i) {
        if let (Some(issue_id), Some(text)) = (args.get(position + 1), args.get(position + 2)) {
            let target = core.jobs.lock().unwrap().iter().find(|job| &job.issue_id == issue_id).map(|job| job.id.clone());
            // Talimat bir dosya yoluysa içeriği okunur (ör. talimat yerine dosya yolu gitti, Claude dosyayı kendisi okumak zorunda kaldı).
            let text = if Path::new(text).is_file() { fs::read_to_string(text).unwrap_or_else(|_| text.clone()) } else { text.clone() };
            match target.map(|job_id| rework_job_inner(handle, core, &job_id, &text)) {
                Some(Ok(())) => {}
                Some(Err(error)) => eprintln!("--rework {}: {}", issue_id, error),
                None => eprintln!("--rework: {} için çalışma kaydı yok", issue_id),
            }
        }
    }
    // `--close ABC-123`: açılışta işi elle kapat.
    if let Some(position) = args.iter().position(|arg| arg == "--close") {
        if let Some(issue_id) = args.get(position + 1) {
            let target = core.jobs.lock().unwrap().iter().find(|job| &job.issue_id == issue_id).map(|job| job.id.clone());
            match target.map(|job_id| close_job_inner(handle, core, &job_id)) {
                Some(Ok(())) => {}
                Some(Err(error)) => eprintln!("--close {}: {}", issue_id, error),
                None => eprintln!("--close: {} için çalışma kaydı yok", issue_id),
            }
        }
    }
    // `--approve ABC-123`: onay bekleyen işin push ve MR adımını onayla (panodaki "Push ve MR'ı gönder").
    for position in args.iter().enumerate().filter(|(_, arg)| arg.as_str() == "--approve").map(|(i, _)| i) {
        if let Some(issue_id) = args.get(position + 1) {
            let target = core.jobs.lock().unwrap().iter().find(|job| &job.issue_id == issue_id && job.status == "awaiting_approval").map(|job| job.id.clone());
            match target.map(|job_id| retry_job_inner(handle, core, &job_id, Some(vec![stop_reason::MR_APPROVAL.to_string()]))) {
                Some(Ok(())) => {}
                Some(Err(error)) => eprintln!("--approve {}: {}", issue_id, error),
                None => eprintln!("--approve: {} onay beklemiyor", issue_id),
            }
        }
    }
    // `--after ABC-731 ABC-719` (tekrarlanabilir): ABC-731, ABC-719'un MR'ı birleşmeden başlamaz. --retry'dan önce işlenir.
    let afters: Vec<(String, String)> = args.iter().enumerate().filter(|(_, arg)| arg.as_str() == "--after")
        .filter_map(|(i, _)| Some((args.get(i + 1)?.clone(), args.get(i + 2)?.clone()))).collect();
    for (issue_id, dep) in &afters {
        let mut jobs = core.jobs.lock().unwrap();
        if let Some(j) = jobs.iter_mut().find(|j| &j.issue_id == issue_id) { if !j.wait_for.contains(dep) { j.wait_for.push(dep.clone()); } }
    }
    // `--start ABC-123` (tekrarlanabilir): ilk eşitlemeden sonra işi başlat (panodaki "Başlat").
    let starts: Vec<String> = args.iter().enumerate().filter(|(_, arg)| arg.as_str() == "--start")
        .filter_map(|(i, _)| args.get(i + 1).cloned()).collect();
    // `--retry ABC-123` (tekrarlanabilir): açılışta işleri kaldığı yerden, komut sırasıyla sürdür. Ardından
    // uygulama kapanınca kesilmiş diğer işler (`auto_resume`) iş listesi sırasıyla kendiliğinden sürer.
    // `--rework`/`--close`/`--approve` ile yukarıda ele alınmış işler artık bekleyen durumda değildir, atlanır.
    let cli_retries: Vec<String> = args.iter().enumerate().filter(|(_, arg)| arg.as_str() == "--retry")
        .filter_map(|(i, _)| args.get(i + 1).cloned()).collect();
    for issue_id in rules::start_order(&cli_retries, auto_resume) {
        let from_cli = cli_retries.contains(&issue_id);
        let target = core.jobs.lock().unwrap().iter().find(|job| job.issue_id == issue_id)
            .filter(|job| from_cli || job.stop_reason.as_deref() == Some(stop_reason::APP_RESTART)).map(|job| job.id.clone());
        match target {
            Some(job_id) => {
                if !from_cli { with_job(core, &job_id, |j| j.logs.push("Uygulama yeniden açıldı; kesilen iş kendiliğinden sürdürülüyor.".into())); }
                if let Err(error) = retry_job_inner(handle, core, &job_id, None) { if from_cli { eprintln!("--retry {}: {}", issue_id, error); } }
            }
            None if from_cli => eprintln!("--retry: {} için çalışma kaydı yok", issue_id),
            None => {}
        }
    }
    (afters, starts)
}

/// Açılış nöbeti: sayfa yüklendikten sonra arayüz `ui_ready` demezse pencere uygulama adresine yeniden yönlendirilir.
/// WebKit'in içerik süreci açılamazsa kendi yeniden yüklemesi boş sayfada kalıyor (ayrıntı `rules::ui_boot_reload_due`).
fn start_ui_boot_watch(app: &tauri::App<Rt>) {
    let Some(window) = app.get_webview_window("main") else { return };
    let fallback = if tauri::is_dev() { app.config().build.dev_url.clone() } else { "tauri://localhost".parse().ok() };
    let Some(url) = window.url().ok().filter(|u| u.scheme() != "about").or(fallback) else { return };
    let handle = app.handle().clone();
    std::thread::spawn(move || {
        let (mut loaded_at, mut reloads) = (std::time::Instant::now(), 0u32);
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let ready = UI_READY.load(Ordering::SeqCst);
            if ready || reloads >= rules::UI_BOOT_MAX_RELOADS { return; }
            if !rules::ui_boot_reload_due(ready, loaded_at.elapsed().as_millis() as u64, reloads) { continue; }
            reloads += 1;
            eprintln!("Arayüz {} sn içinde açılmadı; sayfa yeniden yükleniyor ({}/{}).", loaded_at.elapsed().as_secs(), reloads, rules::UI_BOOT_MAX_RELOADS);
            if let Some(window) = handle.get_webview_window("main") { let _ = window.navigate(url.clone()); }
            loaded_at = std::time::Instant::now();
        }
    });
}

pub fn run() {
    tauri::Builder::<Rt>::new()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            fs::create_dir_all(&data_dir)?;
            provision_from_env(&data_dir).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
            // Eski biçim (v1) okunurken config.v1.json yedeği alınır ve dosya v2 olarak yeniden yazılır.
            let mut config: Config = model::load_config_file(&data_dir.join("config.json"));
            bind_existing_tokens(&data_dir.join("config.json"), &mut config);
            // Bozuk profil açılışı durdurmaz: yerleşik profil kullanılır, hata bağlantı kontrolünde görünür.
            if let Err(error) = config.load_profile() {
                eprintln!("Proje profili yüklenemedi, yerleşik profil kullanılıyor: {error}");
                config.project_profile = profile::ProjectProfile::generic();
            }
            // Okunamayan state.json boş kayıtla açılır; kalıntı temizliği o oturumda hiçbir şey silmez.
            let state_ok = fs::read(data_dir.join("state.json")).ok().is_some_and(|data| serde_json::from_slice::<Persisted>(&data).is_ok());
            let mut saved: Persisted = read_json(&data_dir.join("state.json"));
            let phase_history = progress_history(&fs::read_to_string(data_dir.join("metrics.jsonl")).unwrap_or_default());
            let mut resume_watchers: Vec<String> = Vec::new();
            // Kapanışta akışta olan işler (iş listesi sırasıyla); `auto_resume` açıksa açılışta kendiliğinden sürer.
            let mut auto_resume: Vec<String> = Vec::new();
            for job in &mut saved.jobs {
                // Eski kayıt: günlük zamanları yok; son güncelleme yalnız başlangıç yaklaşımıdır.
                if job.phase_started_at.is_none() { job.phase_started_at = Some(job.updated_at.clone()); }
                if config.flow.auto_resume && rules::resumes_on_start(&job.status) && !(job.status == "watching_ci" && job.mr_iid.is_some()) {
                    auto_resume.push(job.issue_id.clone());
                }
                // Eski kayıtlar: Claude en az bir kez koştuysa oturum vardır. Log satırı yetmez (hazırlıkta düşen iş).
                if !job.session_started && job.metrics.claude_runs > 0 { job.session_started = true; }
                job.advice_pending = false;
                if job.status == "watching_ci" && job.mr_iid.is_some() {
                    resume_watchers.push(job.id.clone());
                } else if ACTIVE_STATUSES.contains(&job.status.as_str()) {
                    if job.resume_phase.is_none() { job.resume_phase = Some(resume_phase_for_status(&job.status).as_str().into()); }
                    let previous = std::mem::replace(&mut job.status, "needs_attention".into());
                    // Kapalı geçen süreyi öğrenmeye katma; son bilinen çalışma anında dondur.
                    let at = chrono::DateTime::parse_from_rfc3339(&job.updated_at)
                        .map(|t| t.with_timezone(&Utc)).unwrap_or_else(|_| Utc::now());
                    note_phase_change(job, &previous, &phase_history, &config, at);
                    job.stop_reason = Some(stop_reason::APP_RESTART.into());
                    job.message = "Uygulama kapanınca çalışma kesildi. Kaldığı yerden devam ettirebilirsiniz.".into();
                }
            }
            // Önceki Slipway kapanırken alt süreçleri ve test yığınları artık kalır (kill_on_drop SIGTERM'de çalışmaz).
            // Yarım kalan işlerin worktree'sinde koşan Slipway Claude'u, check/bench betikleri ve Docker yığınları temizlenir;
            // yoksa sürdürülen oturum "Session ID ... is already in use" ile düşer ve yığın belleği yer.
            // Temizlik (ps, lsof, docker) aşağıda arka planda koşar: setup ana iş parçacığındadır, Docker takılınca pencere
            // donuyordu. Kesilen işler temizlik bitene dek sürdürülmez (`rules::boot_blocks_resume`).
            let interrupted: Vec<(String, String)> = saved.jobs.iter()
                .filter(|j| j.stop_reason.as_deref() == Some(stop_reason::APP_RESTART) && !j.worktree.is_empty())
                .map(|j| (j.issue_id.clone(), j.worktree.clone())).collect();
            // Ölçüm yarıda kesildiyse bench yığınının durum dosyası kalır; sonraki ölçüm "--keep ile açık bırakılmış"
            // deyip başlamaz. Açılışta başka ölçüm koşamayacağı için yığın kaldırılır.
            let bench_down = saved.jobs.iter().any(|j| j.stop_reason.as_deref() == Some(stop_reason::APP_RESTART) && j.resume_phase.as_deref() == Some("bench"));
            // Yönlendirme yalnız aynı kökende izlenir: GitLab PRIVATE-TOKEN başka host'a taşınmasın (`providers::redirect_policy`).
            let client = reqwest::Client::builder().user_agent(USER_AGENT).timeout(Duration::from_secs(25)).redirect(providers::redirect_policy()).build()?;
            let core = Arc::new(Core {
                data_dir, config: Mutex::new(config), issues: Mutex::new(Vec::new()),
                jobs: Mutex::new(saved.jobs), known_ids: Mutex::new(saved.known_ids), reopened_mrs: Mutex::new(saved.reopened_mrs), codex_limited_until: Mutex::new(saved.codex_limited_until), approved_profiles: Mutex::new(saved.approved_profiles), merged_seen: Mutex::new(HashMap::new()),
                initialized: AtomicBool::new(saved.initialized), active: Mutex::new(HashSet::new()), slot_queue: Mutex::new(std::collections::VecDeque::new()),
                cancels: Mutex::new(HashMap::new()), pending_fix: Mutex::new(HashMap::new()), resynced: Mutex::new(HashSet::new()), done_attempted: Mutex::new(HashSet::new()),
                infra_retried: Mutex::new(HashSet::new()), preflight_fresh: Mutex::new(HashSet::new()), sleep_guard: Mutex::new(None),
                state_ok, last_cleanup: Mutex::new(None), last_sweep: Mutex::new(None), cleanup_tried: Mutex::new(HashSet::new()), orphan_warned: Mutex::new(HashMap::new()), issues_synced: AtomicBool::new(false),
                // Anahtar zinciri burada okunmaz: `setup` ana iş parçacığında koşar ve yeni derlemede macOS erişim onayı
                // sorar. Onay beklenirken WebKit süreçleri açılamaz, pencere beyaz kalabilir. Aşağıda arka planda okunur.
                has_tracker_token: AtomicBool::new(false), has_host_token: AtomicBool::new(false), tokens_checked: AtomicBool::new(false),
                host_job_retry_no_permission: AtomicBool::new(false), providers: Default::default(),
                boot_done: AtomicBool::new(false), phase_history: Mutex::new(phase_history), client,
            });
            app.manage(core.clone());
            let handle = app.handle().clone();
            start_ui_boot_watch(app);
            { let (app, core) = (handle.clone(), core.clone());
              tauri::async_runtime::spawn(async move { loop { sleep(Duration::from_millis(UI_EMIT_GAP_MS)).await; flush_ui(&app, &core); } }); }
            // Kullanım sınırı beklemesi bitince iş kendiliğinden sürer; Mac iş akıştayken uyumaz. Token okunana dek
            // `ready` false döner, bekleyen iş erkenden `needs_attention`'a düşmez.
            { let (app, core) = (handle.clone(), core.clone());
              tauri::async_runtime::spawn(async move { loop {
                  resume_due_limits(&app, &core);
                  keep_awake_tick(&core);
                  sleep(Duration::from_secs(20)).await;
              } }); }
            let args: Vec<String> = std::env::args().collect();
            tauri::async_runtime::spawn(async move {
                // Token varlığı temizlikle eşzamanlı okunur (onay penceresi açıksa yalnız bu görev bekler).
                let tokens = { let (app, core) = (handle.clone(), core.clone());
                  tauri::async_runtime::spawn_blocking(move || {
                      if providers::tracker_token().is_ok() { core.has_tracker_token.store(true, Ordering::SeqCst); }
                      if providers::host_token().is_ok() { core.has_host_token.store(true, Ordering::SeqCst); }
                      core.tokens_checked.store(true, Ordering::SeqCst);
                      emit_dashboard(&app, &core);
                  }) };
                let config = core.config.lock().unwrap().clone();
                reap_orphans(&config, &interrupted).await;
                // Onaylanmamış depo profilinin bench betiği açılışta da koşmaz; yol kontrol klasöründe kalmalı.
                let bench_script = bench_script(&config).ok().filter(|_| pending_profile_approval(&core, &config).is_none());
                if let Some(bench_script) = bench_script.filter(|_| bench_down && !checks_dir(&config).is_empty()) {
                    let prefix = config.artifact_prefix();
                    for project in [format!("{prefix}-bench"), format!("{prefix}-bench-dal")] {
                        let mut command = Command::new(platform::bash_program());
                        claude::set_script_env(&mut command, &config, "");
                        command.arg(&bench_script).args(["down", "--project", project.as_str()]);
                        let _ = stdout_within(command, 180).await;
                    }
                }
                // İşler token önbelleği okunduktan sonra sürer: anahtar zinciri onayı aynı anda birkaç kez sorulmasın.
                // `boot_done` da ondan sonra: arada arayüzden yapılan "Yeniden dene" tokenı ayrıca okumaya kalkmaz.
                let _ = tokens.await;
                core.boot_done.store(true, Ordering::SeqCst);
                for job_id in resume_watchers {
                    tauri::async_runtime::spawn(run_queued(handle.clone(), core.clone(), job_id, Phase::WatchCi));
                }
                let (afters, mut starts) = apply_cli_flags(&handle, &core, &args, &auto_resume);
                loop {
                    let is_ready = { let cfg = core.config.lock().unwrap(); ready(&cfg, &core) };
                    if is_ready && sync_internal(&handle, core.clone()).await.is_ok() && !starts.is_empty() {
                        let base = core.config.lock().unwrap().workspace.base_branch.clone();
                        for issue_id in std::mem::take(&mut starts) {
                            let issue = core.issues.lock().unwrap().iter().find(|i| i.id == issue_id).cloned();
                            match issue {
                                Some(issue) => {
                                    let deps: Vec<String> = afters.iter().filter(|(t, _)| t == &issue_id).map(|(_, d)| d.clone()).collect();
                                    if let Err(error) = enqueue_after(handle.clone(), core.clone(), issue, base.clone(), deps) { eprintln!("--start {}: {}", issue_id, error); }
                                }
                                None => eprintln!("--start: {} YouTrack listesinde yok", issue_id),
                            }
                        }
                    }
                    if is_ready { sweep_if_due(&handle, &core); }
                    let seconds = core.config.lock().unwrap().flow.poll_seconds.max(30);
                    sleep(Duration::from_secs(seconds)).await;
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![get_dashboard, ui_ready, save_settings, sync_now, start_issue, stop_job, close_job, advise_job, ask_job, apply_advice, retry_job, rework_job, check_connections, approve_profile, get_check_log, claude_usage, cleanup_leftovers, platform_capabilities,
            setup::inspect_repo, setup::detect_agents, setup::probe_connection, setup::set_ui_locale])
        .run(tauri::generate_context!())
        .expect("Tauri uygulaması başlatılamadı");
}

#[cfg(test)]
mod cleanup_fs_tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("slipway-test-{}-{}-{}", tag, std::process::id(), Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    fn codex_session(base: &Path, day: chrono::NaiveDate, name: &str, contents: &str, modified: u64) {
        let dir = base.join(day.format("%Y/%m/%d").to_string());
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, contents).unwrap();
        // Windows dosya zamanını değiştirmek için yazma (FILE_WRITE_ATTRIBUTES) izniyle açılmış tutamaç ister.
        fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(modified)).unwrap();
    }

    const CODEX_USAGE: &str = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":24,"window_minutes":300},"secondary":{"used_percent":19,"window_minutes":10080}}}}"#;

    #[test]
    fn codex_sessions_use_newest_valid_file_in_last_seven_days() {
        let base = temp("codex-gunler");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        codex_session(&base, today - chrono::Duration::days(6), "onceki.jsonl", CODEX_USAGE, 100);
        codex_session(&base, today, "yeni.jsonl", &CODEX_USAGE.replace("24", "42"), 200);
        codex_session(&base, today, "bos.jsonl", "{}\nbozuk", 300);
        codex_session(&base, today - chrono::Duration::days(7), "eski.jsonl", &CODEX_USAGE.replace("24", "99"), 400);
        codex_session(&base, today, "baska.txt", &CODEX_USAGE.replace("24", "99"), 500);
        assert_eq!(codex_usage_from_sessions(&base, today).unwrap().five_hour.unwrap().utilization, 42.0);
        fs::remove_file(base.join(today.format("%Y/%m/%d").to_string()).join("yeni.jsonl")).unwrap();
        assert_eq!(codex_usage_from_sessions(&base, today).unwrap().five_hour.unwrap().utilization, 24.0);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn codex_sessions_read_at_most_five_files() {
        let base = temp("codex-dosya-siniri");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        codex_session(&base, today, "eski.jsonl", CODEX_USAGE, 100);
        for index in 0..5 { codex_session(&base, today, &format!("bos-{}.jsonl", index), "{}", 200 + index); }
        assert_eq!(codex_usage_from_sessions(&base, today), None);
        codex_session(&base, today, "son.jsonl", CODEX_USAGE, 300);
        assert_eq!(codex_usage_from_sessions(&base, today), parse_codex_rate_limits(CODEX_USAGE));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn codex_sessions_only_read_tail_and_skip_partial_line() {
        let base = temp("codex-son-satirlar");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let prefix = format!("{}\n{}\n", CODEX_USAGE, "ş".repeat(300_000));
        codex_session(&base, today, "buyuk.jsonl", &prefix, 100);
        assert_eq!(codex_usage_from_sessions(&base, today), None);
        let contents = format!("{}{}\n{{\"type\":", prefix, CODEX_USAGE);
        codex_session(&base, today, "buyuk.jsonl", &contents, 100);
        assert_eq!(codex_usage_from_sessions(&base, today), parse_codex_rate_limits(CODEX_USAGE));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn orphan_needs_configured_clone_registry() {
        let base = temp("orphan");
        let repo = base.join("acme-app");
        let wt = base.join("wt").join("ABC-1");
        fs::create_dir_all(repo.join(".git/worktrees/ABC-2")).unwrap();
        fs::create_dir_all(&wt).unwrap();
        // Kayıt klasörü var, işin kaydı yok: yetim.
        fs::write(wt.join(".git"), format!("gitdir: {}\n", repo.join(".git/worktrees/ABC-1").display())).unwrap();
        assert!(orphan_worktree(&wt, &repo));
        // Kayıt duruyor: yetim değil.
        fs::create_dir_all(repo.join(".git/worktrees/ABC-1")).unwrap();
        assert!(!orphan_worktree(&wt, &repo));
        fs::remove_dir(repo.join(".git/worktrees/ABC-1")).unwrap();
        // Ana klon taşındı (kayıt eski yeri gösteriyor): yetim değil.
        let moved = base.join("acme-app-yeni");
        fs::rename(&repo, &moved).unwrap();
        assert!(!orphan_worktree(&wt, &moved));
        assert!(!orphan_worktree(&wt, &repo));
        fs::rename(&moved, &repo).unwrap();
        // `.git/worktrees` hiç yok: yetim değil.
        fs::remove_dir_all(repo.join(".git/worktrees")).unwrap();
        assert!(!orphan_worktree(&wt, &repo));
        // Kayıt başka bir klonu gösteriyor: yetim değil.
        let other = base.join("baska");
        fs::create_dir_all(other.join(".git/worktrees")).unwrap();
        fs::create_dir_all(repo.join(".git/worktrees")).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", other.join(".git/worktrees/ABC-1").display())).unwrap();
        assert!(!orphan_worktree(&wt, &repo));
        // `.git` klasörse yetim değil.
        fs::remove_file(wt.join(".git")).unwrap();
        fs::create_dir_all(wt.join(".git")).unwrap();
        assert!(!orphan_worktree(&wt, &repo));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn archive_lines_are_appended_synced_and_recover_half_line() {
        let base = temp("jsonl");
        let path = base.join("state-archive.jsonl");
        append_lines(&path, "{\"a\":1}\n").unwrap();
        append_lines(&path, "{\"b\":2}\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}\n{\"b\":2}\n");
        // Kesilmiş yazım: dosya yarım satırla bitiyor. Yeni satır kendi satırında başlar.
        fs::write(&path, "{\"a\":1}\n{\"b\":").unwrap();
        append_lines(&path, "{\"c\":3}\n").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "{\"a\":1}\n{\"b\":\n{\"c\":3}\n");
        let parsed: Vec<bool> = text.lines().map(|l| serde_json::from_str::<Value>(l).is_ok()).collect();
        assert_eq!(parsed, vec![true, false, true]);
        // Boş dosyaya baştaki satır sonu eklenmez.
        let empty = base.join("bos.jsonl");
        fs::write(&empty, "").unwrap();
        append_lines(&empty, "x\n").unwrap();
        assert_eq!(fs::read_to_string(&empty).unwrap(), "x\n");
        // Benzersiz geçici dosya: yazımdan sonra geride tmp kalmaz.
        save_json(&base.join("state.json"), &json!({"jobs": []})).unwrap();
        let leftovers: Vec<String> = fs::read_dir(&base).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("tmp")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn archive_keeps_source_dirs_named_build_and_is_verified() {
        let base = temp("arsiv");
        let wt = base.join("ABC-1");
        for dir in ["build", "dist", "target", "src/build", "frontend/node_modules/x", ".venv/lib", "app/__pycache__"] {
            fs::create_dir_all(wt.join(dir)).unwrap();
        }
        fs::write(wt.join("build/a.py"), "a").unwrap();
        fs::write(wt.join("src/build/b.py"), "b").unwrap();
        fs::write(wt.join("dist/c.txt"), "c").unwrap();
        fs::write(wt.join("target/d.rs"), "d").unwrap();
        fs::write(wt.join("frontend/node_modules/x/e.js"), "e").unwrap();
        fs::write(wt.join(".venv/lib/f"), "f").unwrap();
        fs::write(wt.join("app/__pycache__/g.pyc"), "g").unwrap();
        let target = base.join("ABC-1-kalinti.tar.gz");
        write_dir_archive(&base, wt.file_name().unwrap(), &target).await.unwrap();
        let out = std::process::Command::new("/usr/bin/tar").arg("-tzf").arg(&target).output().unwrap();
        let listing = String::from_utf8_lossy(&out.stdout).to_string();
        for kept in ["ABC-1/build/a.py", "ABC-1/src/build/b.py", "ABC-1/dist/c.txt", "ABC-1/target/d.rs"] {
            assert!(listing.lines().any(|l| l == kept), "{kept}: {listing}");
        }
        for skipped in ["node_modules", ".venv", "__pycache__"] { assert!(!listing.contains(skipped), "{skipped}"); }
        // Okunamayan kaynak: hata, yarım arşiv kalmaz.
        let bad = base.join("yok-kalinti.tar.gz");
        assert!(write_dir_archive(&base, std::ffi::OsStr::new("yok"), &bad).await.is_err());
        assert!(!bad.exists());
        fs::remove_dir_all(&base).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(project: &str, kind: &str, state: &str) -> Issue {
        Issue { id: "ABC-1".into(), summary: "Örnek".into(), description: String::new(),
            project: project.into(), kind: kind.into(), state: state.into(), url: String::new(), updated: 0, mr_url: None, mr_state: None, mr_iid: None, mr_pipeline: None, mr_merge_status: None, mr_primary: false, comments: Vec::new(), open_dependencies: Vec::new(), auto_start_block: None }
    }

    /// Canlı veride salt okuma kuru koşu (R5): hiçbir şey silmez, uygulama verisine yazmaz. MR durumları GitLab'e
    /// gidilmeden `SLIPWAY_CLEANUP_MRS` JSON dosyasından okunur ({"<iid>": {"state": "merged", "sha": "..."}}).
    /// `cargo test live_cleanup_dry_run -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_cleanup_dry_run() {
        let data = PathBuf::from(std::env::var("HOME").unwrap()).join("Library/Application Support/dev.slipway.app");
        // Salt okuma: göç bellekte yapılır, dosyaya ve yedeğe yazılmaz.
        let raw: Value = serde_json::from_slice(&fs::read(data.join("config.json")).unwrap()).expect("config.json okunmalı");
        let (config, _) = model::parse_config(raw).expect("config.json yüklenmeli");
        let raw = fs::read(data.join("state.json")).unwrap();
        let state_ok = serde_json::from_slice::<Persisted>(&raw).is_ok();
        let saved: Persisted = serde_json::from_slice(&raw).unwrap_or_default();
        let mut scan = cleanup_scan(&config, &data, &saved.jobs, &HashSet::new(), state_ok, None).await.unwrap();
        println!("state_ok={} notlar={:?}\nGitLab'e sorulacak MR'lar: {:?}", state_ok, scan.notes, scan.mr_iids);
        let mrs: HashMap<u64, (MrState, Option<String>)> = match rules::branded_var("CLEANUP_MRS", |k| std::env::var(k).ok()) {
            Some(path) => serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap().as_object().unwrap().iter()
                .map(|(k, m)| (k.parse().unwrap(), (MrState::from_gitlab(m["state"].as_str()), m["sha"].as_str().map(str::to_string)))).collect(),
            None => HashMap::new(),
        };
        cleanup_probe(&mut scan.input, &mrs).await;
        for j in scan.input.jobs.iter().filter(|j| j.worktree_real.is_some() || j.branch_exists) {
            println!("iş {} durum={} mr={:?} {:?} worktree={} dal_var={} kirli={:?} pushsuz={:?}", j.issue_id, j.status, j.mr_iid, j.mr,
                j.worktree_real.is_some(), j.branch_exists, j.dirty, j.unpushed);
        }
        println!("yığınlar: {:?}", scan.input.stacks.iter().map(|s| (&s.project, s.newest)).collect::<Vec<_>>());
        let plan = cleanup_plan(&scan.input);
        let mut bytes = 0;
        println!("\n== SİLİNECEK worktree/dal ==");
        for w in &plan.worktrees {
            let size = match &w.path { Some(p) => disk_bytes(p).await, None => 0 };
            let readable = match &w.path { Some(p) => own_worktree(p).await, None => true };
            bytes += size;
            println!("{} yol={:?} dal={:?} saklama={:?} git_okunur={} boyut={} MB", w.issue_id, w.path, w.branch, w.save, readable, size / 1048576);
        }
        println!("== SİLİNECEK yığınlar ==\n{:?}", plan.stacks);
        println!("== SİLİNECEK taban/ölçüm klasörleri ==");
        for d in &plan.dirs { let size = disk_bytes(d).await; bytes += size; println!("{} {} MB", d.display(), size / 1048576); }
        println!("== SİLİNECEK kontrol dosyaları ({}) ==", plan.check_files.len());
        for f in &plan.check_files { println!("{}", f.display()); }
        println!("== BIRAKILANLAR ==");
        for k in &plan.kept { println!("{}", k); }
        println!("Toplam yaklaşık {:.2} GB", bytes as f64 / 1073741824.0);
        // Akışta iş yokken (etkin iş beklemeye düşmüş sayılır, yine korunur) taban/ölçüm klasörlerinden silinecekler.
        let mut idle = scan.input.clone();
        for j in idle.jobs.iter_mut() { if ACTIVE_STATUSES.contains(&j.status.as_str()) { j.status = "needs_attention".into(); } }
        println!("== Akış boşken ayrıca silinecek taban/ölçüm klasörleri ==");
        let mut idle_bytes = 0;
        for d in &cleanup_plan(&idle).dirs { let size = disk_bytes(d).await; idle_bytes += size; println!("{} {} MB", d.display(), size / 1048576); }
        println!("Akış boşken ek {:.2} GB", idle_bytes as f64 / 1073741824.0);
    }

    // Gerçek GitLab, token deposu veya uygulama durumu kullanılmaz.
    struct FakeCiApi {
        base: String,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeCiApi {
        fn drop(&mut self) { self.task.abort(); }
    }

    async fn fake_ci_api(jobs_status: u16, jobs: Value, trace_status: u16, trace: &str) -> FakeCiApi {
        fake_api(vec![
            ("/pipelines/12/jobs", jobs_status, jobs.to_string()),
            ("/jobs/1/trace", 200, "eski kod hatası izi".into()),
            ("/jobs/2/trace", trace_status, trace.to_string()),
        ]).await
    }

    /// Yol → (durum, gövde) eşlemeli sahte GitLab; eşlenmeyen yol 404.
    async fn fake_api(routes: Vec<(&'static str, u16, String)>) -> FakeCiApi {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buffer).await.unwrap();
                    if n == 0 { break; }
                    request.extend_from_slice(&buffer[..n]);
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("");
                let (status, body) = routes.iter().find(|(p, _, _)| *p == path).map(|(_, s, b)| (*s, b.clone()))
                    .unwrap_or((404, r#"{"message":"unexpected path"}"#.into()));
                let response = format!("HTTP/1.1 {} test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, body.len(), body);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        FakeCiApi { base, task }
    }

    fn stale_ci_pipeline() -> PipelineInfo {
        PipelineInfo { id: 12, sha: "abc".into(), status: "failed".into(),
            failed_jobs: vec![FailedJob { id: 1, name: "eski-test".into(), failure_reason: "script_failure".into(), ..Default::default() }],
            ..Default::default() }
    }

    #[tokio::test]
    async fn ci_slot_refresh_replaces_jobs_reasons_and_logs_for_same_failed_pipeline() {
        let api = fake_ci_api(200, json!([
            {"id":1,"name":"eski-test","status":"success"},
            {"id":2,"name":"yeni-test","status":"failed","failure_reason":"script_failure"},
            {"id":3,"name":"opsiyonel","status":"failed","allow_failure":true}
        ]), 200, "güncel kod hatası izi").await;
        let client = reqwest::Client::new();
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let stored = stale_ci_pipeline();
        let CiFixRefresh::Ready(pipeline, traces) = refresh_ci_fix(&gl, &stored, Some("abc"), Some(&stored), true).await.unwrap()
            else { panic!("güncel kod hatası tur açmalı") };
        assert_eq!(pipeline.failed_jobs.len(), 1);
        assert_eq!(pipeline.failed_jobs[0].id, 2);
        assert_eq!(pipeline.failed_jobs[0].failure_reason, "script_failure");
        assert_eq!(traces[0].0.id, 2);
        assert_eq!(traces[0].1, "güncel kod hatası izi");
    }

    #[tokio::test]
    async fn ci_slot_refresh_returns_to_watch_for_current_infra_reason() {
        let api = fake_ci_api(200, json!([{"id":2,"name":"test","status":"failed","failure_reason":"runner_interrupted"}]), 200, "runner lost").await;
        let client = reqwest::Client::new();
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let stored = stale_ci_pipeline();
        assert!(matches!(refresh_ci_fix(&gl, &stored, Some("abc"), Some(&stored), true).await.unwrap(),
            CiFixRefresh::Rewatch(rules::StoredCiFix::AllInfra)));
        // Ayar kapalıyken eski altyapı politikası korunur, yine de güncel veri kullanılır.
        let CiFixRefresh::Ready(pipeline, _) = refresh_ci_fix(&gl, &stored, Some("abc"), Some(&stored), false).await.unwrap()
            else { panic!("altyapı ayrımı kapalı") };
        assert_eq!(pipeline.failed_jobs[0].failure_reason, "runner_interrupted");
    }

    #[tokio::test]
    async fn ci_slot_refresh_classifies_infra_from_current_log() {
        let api = fake_ci_api(200, json!([{"id":2,"name":"test","status":"failed","failure_reason":""}]),
            200, "ERROR: Job failed (system failure): pod gone").await;
        let client = reqwest::Client::new();
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let stored = stale_ci_pipeline();
        assert!(matches!(refresh_ci_fix(&gl, &stored, Some("abc"), Some(&stored), true).await.unwrap(),
            CiFixRefresh::Rewatch(rules::StoredCiFix::AllInfra)));
    }

    #[tokio::test]
    async fn ci_slot_refresh_never_opens_with_unreadable_jobs_or_logs() {
        // Geçici okuma hatası (5xx) bayat izle tur açmaz; hata geçici sayılır, iş izlemeye döner.
        for (jobs_status, trace_status) in [(500, 200), (200, 500), (503, 200), (200, 502)] {
            let api = fake_ci_api(jobs_status, json!([{"id":2,"name":"test","status":"failed","failure_reason":"script_failure"}]), trace_status, "log error").await;
            let client = reqwest::Client::new();
            let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
            let stored = stale_ci_pipeline();
            let error = refresh_ci_fix(&gl, &stored, Some("abc"), Some(&stored), true).await.unwrap_err();
            assert_eq!(error.kind, rules::CiRead::Transient, "{}", error.message);
        }
    }

    #[tokio::test]
    async fn ci_slot_refresh_permission_denial_is_not_transient() {
        for (jobs_status, trace_status) in [(403, 200), (200, 403), (401, 200)] {
            let api = fake_ci_api(jobs_status, json!([{"id":2,"name":"test","status":"failed","failure_reason":"script_failure"}]), trace_status, "log error").await;
            let client = reqwest::Client::new();
            let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
            let stored = stale_ci_pipeline();
            let error = refresh_ci_fix(&gl, &stored, Some("abc"), Some(&stored), true).await.unwrap_err();
            assert_eq!(error.kind, rules::CiRead::Fatal, "{}", error.message);
            // Yetki reddi mevcut durma yoluna gider.
            let (reason, _) = split_reason(&ci_refresh_error(error.message));
            assert_eq!(reason, stop_reason::INFRA_ERROR);
        }
    }

    #[test]
    fn job_without_read_failure_counter_loads() {
        let job: Job = serde_json::from_str(r#"{"id":"j","issue_id":"ABC-1","title":"t","branch":"b","base_branch":"master","worktree":"/w","status":"watching_ci","message":"m","logs":[],"mr_url":null,"mr_iid":7,"ci_status":"failed","session_id":"s","created_at":"c","updated_at":"u","ci_round":1}"#).unwrap();
        assert_eq!(job.ci_read_failures, 0);
    }

    fn test_job(failures: u32) -> Job {
        let mut job: Job = serde_json::from_str(r#"{"id":"j","issue_id":"ABC-1","title":"t","branch":"b","base_branch":"master","worktree":"/w","status":"watching_ci","message":"m","logs":[],"mr_url":null,"mr_iid":7,"ci_status":"failed","session_id":"s","created_at":"c","updated_at":"u","ci_round":1}"#).unwrap();
        job.ci_read_failures = failures;
        job
    }

    /// Diske, anahtar zincirine ve arayüze dokunmayan bellek içi çekirdek.
    fn test_core(jobs: Vec<Job>) -> Core {
        Core {
            data_dir: std::env::temp_dir().join("slipway-test-yok"), config: Mutex::new(Config::default()), issues: Mutex::new(Vec::new()),
            jobs: Mutex::new(jobs), known_ids: Mutex::new(HashSet::new()), reopened_mrs: Mutex::new(HashMap::new()), codex_limited_until: Mutex::new(None), approved_profiles: Mutex::new(HashMap::new()), merged_seen: Mutex::new(HashMap::new()), initialized: AtomicBool::new(true),
            active: Mutex::new(HashSet::new()), slot_queue: Mutex::new(std::collections::VecDeque::new()),
            cancels: Mutex::new(HashMap::new()), pending_fix: Mutex::new(HashMap::new()), resynced: Mutex::new(HashSet::new()),
            done_attempted: Mutex::new(HashSet::new()), infra_retried: Mutex::new(HashSet::new()), preflight_fresh: Mutex::new(HashSet::new()),
            sleep_guard: Mutex::new(None), state_ok: true, last_cleanup: Mutex::new(None), last_sweep: Mutex::new(None),
            cleanup_tried: Mutex::new(HashSet::new()), orphan_warned: Mutex::new(HashMap::new()), issues_synced: AtomicBool::new(false), has_tracker_token: AtomicBool::new(false), has_host_token: AtomicBool::new(false),
            tokens_checked: AtomicBool::new(false), host_job_retry_no_permission: AtomicBool::new(false), boot_done: AtomicBool::new(true),
            phase_history: Mutex::new(Vec::new()), client: reqwest::Client::new(), providers: Default::default(),
        }
    }

    #[test]
    fn existing_config_gets_token_binding_once_and_new_install_does_not() {
        let dir = std::env::temp_dir().join(format!("slipway-bind-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut fresh = Config::default();
        bind_existing_tokens(&path, &mut fresh);
        assert!(fresh.host.token_origin.is_empty() && !path.exists(), "ayar dosyası yoksa bağ kurulmaz");
        let mut existing = Config::default();
        existing.host.url = "https://gitlab.example.com".into();
        existing.tracker.url = "https://youtrack.example.com".into();
        save_json(&path, &existing).unwrap();
        let mut config = model::load_config_file(&path);
        assert!(config.host.token_origin.is_empty());
        bind_existing_tokens(&path, &mut config);
        assert_eq!(config.host.token_origin, "gitlab https://gitlab.example.com:443");
        assert_eq!(config.tracker.token_origin, "youtrack https://youtrack.example.com:443");
        let reread = model::load_config_file(&path);
        assert_eq!(reread.host.token_origin, config.host.token_origin, "config.json'a yazıldı");
        assert!(!fs::read_to_string(&path).unwrap().contains("token\":"), "belirteç config'e yazılmaz");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repository_profile_needs_approval_until_digest_is_recorded() {
        let repo = std::env::temp_dir().join(format!("slipway-approval-{}", Uuid::new_v4()));
        fs::create_dir_all(repo.join(".slipway")).unwrap();
        let core = test_core(vec![]);
        let mut config = Config::default();
        config.workspace.repo_path = repo.to_string_lossy().into();
        config.host.repo = "acme/app".into();
        // Depoda profil yok: yerleşik profil onay istemez.
        config.load_profile().unwrap();
        assert_eq!(config.profile().name, "generic");
        assert!(pending_profile_approval(&core, &config).is_none());
        fs::write(repo.join(".slipway/profile.toml"), "deny_extra = [\"Bash(terraform:*)\"]\n[checks]\nscript = \"c.sh\"\n").unwrap();
        config.load_profile().unwrap();
        let pending = pending_profile_approval(&core, &config).expect("yeni depo profili onay ister");
        let error = profile_approval_error(&pending);
        assert_eq!(split_reason(&error).0, stop_reason::PROFILE_APPROVAL);
        assert!(error.contains("Proje profili değişti, onaylayın") && error.contains("checks.script = c.sh") && error.contains("Bash(terraform:*)"));
        core.approved_profiles.lock().unwrap().insert(pending.path.clone(), pending.digest.clone());
        assert!(pending_profile_approval(&core, &config).is_none(), "onaylı karma");
        fs::write(repo.join(".slipway/profile.toml"), "[checks]\nscript = \"other.sh\"\n").unwrap();
        config.load_profile().unwrap();
        assert!(pending_profile_approval(&core, &config).is_some(), "içerik değişince yeniden sorulur");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn phase_timing_persists_metrics_and_snapshot_without_changing_flow() {
        let dir = std::env::temp_dir().join(format!("slipway-progress-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut job = test_job(0);
        job.status = "coding".into();
        job.phase_started_at = Some((Utc::now() - chrono::Duration::minutes(5)).to_rfc3339());
        let mut core = test_core(vec![job]); core.data_dir = dir.clone();
        with_job(&core, "j", |j| j.status = "checking_local".into());
        with_job(&core, "j", |j| j.message = "günlük güncellemesi".into());
        let records = fs::read_to_string(dir.join("metrics.jsonl")).unwrap();
        let dashboard = snapshot(&core);
        persist(&core).unwrap();
        let saved: Persisted = read_json(&dir.join("state.json"));
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(records.lines().count(), 1);
        assert_eq!(progress_history(&records)[0].phase, "coding");
        assert_eq!(dashboard.jobs[0].status, "checking_local");
        assert!(dashboard.jobs[0].progress.is_some());
        assert_eq!(saved.jobs[0].phase_durations.len(), 1);
        assert!(saved.jobs[0].phase_started_at.is_some());
        assert!(saved.jobs[0].progress.is_none());
    }

    const MR_OK: &str = r#"{"sha":"abc","state":"opened","head_pipeline":null}"#;

    #[tokio::test]
    async fn latest_pipeline_permission_denial_stops_job_at_once() {
        // MR, pipeline listesi ya da pipeline okumasında 401/403: hata kalıcıdır, ilk okumada iş yetki hatasıyla durur.
        let cases: Vec<Vec<(&'static str, u16, String)>> = vec![
            vec![("/merge_requests/7", 403, r#"{"message":"403 Forbidden"}"#.into())],
            vec![("/merge_requests/7", 401, r#"{"message":"401 Unauthorized"}"#.into())],
            vec![("/merge_requests/7", 200, MR_OK.into()), ("/merge_requests/7/pipelines", 403, r#"{"message":"403 Forbidden"}"#.into())],
            vec![("/merge_requests/7", 200, MR_OK.into()), ("/merge_requests/7/pipelines", 200, r#"[{"id":12,"sha":"abc","status":"failed"}]"#.into()),
                ("/pipelines/12", 403, r#"{"message":"403 Forbidden"}"#.into())],
        ];
        for routes in cases {
            let api = fake_api(routes).await;
            let client = reqwest::Client::new();
            let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
            let error = latest_mr_pipeline_on(&gl, 7, Some("abc")).await.unwrap_err();
            assert_eq!(error.kind, rules::CiRead::Fatal, "{}", error.message);
            let core = test_core(vec![test_job(0)]);
            let stopped = note_ci_read(&core, "j", Some(&error)).unwrap_err();
            let (reason, message) = split_reason(&stopped);
            assert_eq!(reason, stop_reason::INFRA_ERROR);
            assert!(message.contains("HTTP 40"), "{}", message);
            assert_eq!(job_copy(&core, "j").unwrap().ci_read_failures, 0);
        }
    }

    #[tokio::test]
    async fn latest_pipeline_transient_error_and_missing_pipeline_are_distinct() {
        let api = fake_api(vec![("/merge_requests/7", 200, MR_OK.into()), ("/merge_requests/7/pipelines", 503, "<html>".into())]).await;
        let client = reqwest::Client::new();
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        assert_eq!(latest_mr_pipeline_on(&gl, 7, Some("abc")).await.unwrap_err().kind, rules::CiRead::Transient);
        // MR okunamazsa (5xx) yerel HEAD esas alınır; MR'da hiç pipeline yoksa okuma başarılıdır ve `None` açıkça döner.
        let api = fake_api(vec![("/merge_requests/7", 502, "<html>".into()), ("/merge_requests/7/pipelines", 200, "[]".into())]).await;
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let (head, latest) = latest_mr_pipeline_on(&gl, 7, Some("abc")).await.unwrap();
        assert_eq!((head, latest.map(|p| p.id)), (None, None));
        let api = fake_api(vec![("/merge_requests/7", 200, MR_OK.into()), ("/merge_requests/7/pipelines", 200, r#"[{"id":12,"sha":"abc","status":"running"}]"#.into()),
            ("/pipelines/12", 200, r#"{"id":12,"sha":"abc","status":"failed"}"#.into())]).await;
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let (head, latest) = latest_mr_pipeline_on(&gl, 7, None).await.unwrap();
        assert_eq!(head.as_deref(), Some("abc"));
        assert_eq!(latest.map(|p| (p.id, p.status)), Some((12, "failed".to_string())));
    }

    #[test]
    fn watch_list_permission_denial_stops_instead_of_retrying_forever() {
        for error in ["GitLab HTTP 403 Forbidden (/merge_requests/7/pipelines): \"403 Forbidden\"", "GitLab HTTP 401 Unauthorized (/merge_requests/7/pipelines): null"] {
            let (reason, message) = split_reason(&watch_list_stop(error).expect("yetki reddi durdurmalı"));
            assert_eq!(reason, stop_reason::INFRA_ERROR);
            assert!(message.contains(error));
        }
        for error in ["GitLab HTTP 503 Service Unavailable (/merge_requests/7/pipelines): null", "error sending request", "GitLab HTTP 429 Too Many Requests (/x): null"] {
            assert!(watch_list_stop(error).is_none(), "{}", error);
        }
    }

    #[tokio::test]
    async fn undecodable_gitlab_body_is_a_transient_read() {
        // Job listesi 200 döndü ama gövde yarım; reqwest "error decoding response body" verdi.
        let api = fake_api(vec![("/pipelines/12/jobs", 200, r#"[{"id":2,"name":"te"#.into())]).await;
        let client = reqwest::Client::new();
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let error = gl.pipeline_jobs(12).await.unwrap_err();
        assert!(error.message.contains(rules::TRANSIENT_READ_MARK) && error.message.contains("decoding"), "{}", error);
        assert_eq!(rules::ci_read_kind(&error.message), rules::CiRead::Transient);
    }

    #[test]
    fn watch_decode_error_keeps_watching_until_limit() {
        let error = format!("{}: error decoding response body", rules::TRANSIENT_READ_MARK);
        let core = test_core(vec![test_job(0)]);
        let mut streak = None;
        assert_eq!(note_watch_read(&core, "j", "Pipeline #12 job listesi okunamadı", &error, &mut streak).unwrap(), 1);
        assert_eq!(note_watch_read(&core, "j", "Pipeline #12 job listesi okunamadı", &error, &mut streak).unwrap(), 2);
        let stopped = note_watch_read(&core, "j", "Pipeline #12 job listesi okunamadı", &error, &mut streak).unwrap_err();
        let (reason, message) = split_reason(&stopped);
        assert_eq!(reason, stop_reason::INFRA_ERROR);
        assert!(message.contains("3 kez") && message.contains("decoding"), "{}", message);
        assert_eq!(job_copy(&core, "j").unwrap().ci_read_failures, 0);
        // Ham (işaretsiz) metin de geçici sayılır: eski "error" durması olmaz.
        let core = test_core(vec![test_job(0)]);
        assert_eq!(note_watch_read(&core, "j", "x", "error decoding response body", &mut None).unwrap(), 1);
    }

    #[test]
    fn watch_read_success_ends_own_streak_only() {
        // CI düzeltmesi öncesi okumada 1 hata vardı; izleyicinin hatası ardından başarılı okuma sayacı 1'e döndürür.
        let error = format!("{}: error decoding response body", rules::TRANSIENT_READ_MARK);
        let core = test_core(vec![test_job(1)]);
        let mut streak = None;
        assert_eq!(note_watch_read(&core, "j", "x", &error, &mut streak).unwrap(), 2);
        watch_read_ok(&core, "j", &mut streak);
        assert_eq!(job_copy(&core, "j").unwrap().ci_read_failures, 1);
        assert!(streak.is_none());
        // Hata dizisi yokken başarılı okuma sayaca dokunmaz.
        watch_read_ok(&core, "j", &mut streak);
        assert_eq!(job_copy(&core, "j").unwrap().ci_read_failures, 1);
        // Yetki reddi beklemeden durdurur.
        let core = test_core(vec![test_job(0)]);
        let stopped = note_watch_read(&core, "j", "x", "GitLab HTTP 403 Forbidden (/pipelines/12/jobs): null", &mut None).unwrap_err();
        assert_eq!(split_reason(&stopped).0, stop_reason::INFRA_ERROR);
    }

    #[test]
    fn ci_read_counter_restarts_after_stop_and_resume() {
        let transient = CiReadError::transient("bağlantı koptu".into());
        // Sayaç 2 iken sıfırlanmazsa ilk hata işi durdurur (eski davranış).
        let core = test_core(vec![test_job(2)]);
        assert!(note_ci_read(&core, "j", Some(&transient)).is_err());
        // İş durdu (her durma yolu) ve kullanıcı devam dedi: ilk tek hata işi durdurmaz.
        let core = test_core(vec![test_job(2)]);
        reset_ci_read_failures(&core, "j");
        with_job(&core, "j", clear_ci_read_failures);
        assert_eq!(note_ci_read(&core, "j", Some(&transient)).unwrap(), Some(1));
    }

    #[test]
    fn new_push_resets_ci_read_counter() {
        let core = test_core(vec![test_job(2)]);
        record_push(&core, "j", "def");
        record_push(&core, "j", "def");
        let job = job_copy(&core, "j").unwrap();
        assert_eq!(job.ci_read_failures, 0);
        assert_eq!(job.commits, vec!["def".to_string()]);
    }

    #[tokio::test]
    async fn ci_slot_refresh_never_opens_without_current_pipeline() {
        let api = fake_ci_api(200, json!([]), 200, "").await;
        let client = reqwest::Client::new();
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let stored = stale_ci_pipeline();
        assert!(refresh_ci_fix(&gl, &stored, Some("abc"), None, true).await.is_err());
        assert!(matches!(refresh_ci_fix(&gl, &stored, Some("moved"), Some(&stored), true).await.unwrap(),
            CiFixRefresh::Rewatch(rules::StoredCiFix::Moved(CiFixGate::HeadMoved))));
    }

    #[tokio::test]
    async fn ci_slot_refresh_returns_to_watch_without_blocking_jobs() {
        let api = fake_ci_api(200, json!([{"id":2,"name":"optional","status":"failed","allow_failure":true}]), 200, "").await;
        let client = reqwest::Client::new();
        let gl = GitLab { client: &client, base: api.base.clone(), token: "fake".into() };
        let stored = stale_ci_pipeline();
        assert!(matches!(refresh_ci_fix(&gl, &stored, Some("abc"), Some(&stored), true).await.unwrap(),
            CiFixRefresh::Rewatch(rules::StoredCiFix::NoBlocking)));
    }

    #[test]
    fn unverified_gate_stops_without_mr_approval() {
        let config = { let mut c = Config::default(); c.flow.require_mr_approval = false; c };
        let summary = CheckSummary { failed_tests: vec![FailedTest { file: "a.py".into(), name: "test_unknown".into(),
            classification: "unknown".into(), ..Default::default() }], ..Default::default() };
        let error = require_verified_checks(&config, Some(&summary), &[], CheckGate::Fix).unwrap_err();
        let (reason, message) = split_reason(&error);
        assert_eq!(reason, stop_reason::UNVERIFIED_CHECKS);
        assert!(message.contains("a.py::test_unknown"));
        assert!(require_verified_checks(&config, None, &["saved.py::test_old".into()], CheckGate::Push).is_err());
        let enabled = { let mut c = config; c.flow.allow_unverified_unchanged_tree = true; c };
        assert!(require_verified_checks(&enabled, Some(&summary), &[], CheckGate::Fix).is_ok());
    }

    fn timing_check_summary() -> CheckSummary {
        serde_json::from_value(json!({
            "ok": false, "baseline": "done",
            "steps": [{"name": "backend-unit", "ok": false, "summary": "1 failed"}],
            "failed_tests": [{
                "file": "backend/tests/unit/catalog/test_price_cache.py",
                "name": "tests/unit/catalog/test_price_cache.py::test_bulk_price_lookup_under_budget",
                "step": "backend-unit", "area": "backend", "related": null,
                "classification": "uncertain_timing",
                "reason": "eş yükte zamanlama karşılaştırması karışık, eksik veya tutarlı dal gerilemesi göstermiyor",
                "timing_pairs": [{"base": "passed", "head": "failed"},
                    {"base": "failed", "head": "passed"}, {"base": null, "head": null}]
            }]
        })).unwrap()
    }

    fn related_check_test() -> FailedTest {
        FailedTest { file: "backend/tests/unit/test_feature.py".into(), name: "test_feature".into(),
            step: "backend-unit".into(), classification: "related".into(), related: Some(true), ..Default::default() }
    }

    #[test]
    fn uncertain_timing_only_requires_user_review_even_with_opt_in() {
        let summary = timing_check_summary();
        for allow in [false, true] {
            let config = { let mut c = Config::default(); c.flow.allow_unverified_unchanged_tree = allow; c.flow.require_mr_approval = false; c };
            let error = require_verified_checks(&config, Some(&summary), &[], CheckGate::Fix).unwrap_err();
            let (reason, message) = split_reason(&error);
            assert_eq!(reason, stop_reason::UNVERIFIED_CHECKS);
            assert!(message.contains("zamanlamada belirsiz") && message.contains(&summary.failed_tests[0].name));
            assert!(!matches!(check_outcome(&summary), CheckOutcome::Related(_) | CheckOutcome::Pass));
            let keys = vec![failed_test_key(&summary.failed_tests[0])];
            assert!(require_verified_checks(&config, Some(&summary), &keys, CheckGate::Push).is_err());
            assert!(rules::unverified_only_repeat(allow, &keys, &summary, false, "").is_none());
            assert!(baseline_verification_targets(&summary).is_empty());
        }
        let saved = serde_json::to_value(&summary).unwrap();
        assert_eq!(saved["failed_tests"][0]["timing_pairs"][0], json!({"base":"passed", "head":"failed"}));
        assert_eq!(saved["failed_tests"][0]["timing_pairs"][2], json!({"base":null, "head":null}));
    }

    #[test]
    fn uncertain_timing_with_related_opens_fix_with_information_only_note() {
        let mut summary = timing_check_summary();
        let related = related_check_test();
        summary.failed_tests.push(related.clone());
        let CheckOutcome::Related(list) = check_outcome(&summary) else { panic!("Claude turu açılmalı") };
        assert_eq!(list, vec![related]);
        for allow in [false, true] {
            let config = { let mut c = Config::default(); c.flow.allow_unverified_unchanged_tree = allow; c };
            assert!(require_verified_checks(&config, Some(&summary), &[], CheckGate::Fix).is_ok());
            assert!(require_verified_checks(&config, Some(&summary), &[], CheckGate::Push).is_err());
        }
        let prompt = prompts::fix_checks(&Issue::default(), 1, 3, &summary, &list, "");
        let (fix, information) = prompt.split_once("Zamanlamada belirsiz testler (yalnız bilgi; düzeltme istenmiyor):").unwrap();
        assert!(fix.contains("test_feature") && !fix.contains(&summary.failed_tests[0].name));
        assert!(information.contains(&summary.failed_tests[0].name));
        assert!(information.contains(&summary.failed_tests[0].reason));
        assert!(information.contains("Bu testleri düzeltme"));
    }

    #[test]
    fn related_only_keeps_existing_fix_behavior() {
        let mut summary = timing_check_summary();
        summary.failed_tests = vec![related_check_test()];
        let CheckOutcome::Related(list) = check_outcome(&summary) else { panic!("Claude turu açılmalı") };
        assert_eq!(list, summary.failed_tests);
        assert!(require_verified_checks(&Config::default(), Some(&summary), &[], CheckGate::Fix).is_ok());
        assert!(require_verified_checks(&Config::default(), Some(&summary), &[], CheckGate::Push).is_ok());
        let prompt = prompts::fix_checks(&Issue::default(), 1, 3, &summary, &list, "");
        assert!(prompt.contains("test_feature") && prompt.contains("Bunları düzelt"));
        assert!(!prompt.contains("Zamanlamada belirsiz testler"));
    }

    #[test]
    fn old_config_without_cleanup_flag_loads_with_cleanup_on() {
        let config = model::migrate_v1_to_v2(serde_json::json!({"youtrack_url":"https://y","base_branch":"master","keep_awake":false}));
        assert!(config.flow.cleanup_enabled && !config.flow.keep_awake);
    }

    #[test]
    fn branches_have_portable_names() {
        assert_eq!(slug("Çok adımlı SQL: doğru sonuç!"), "cok-adimli-sql-dogru-sonuc");
    }

    #[test]
    fn only_mapped_development_work_is_eligible() {
        let config = { let mut c = Config::default(); c.tracker.project = "ABC".into(); c };
        assert!(eligible(&issue("ABC", "Bug", "Open"), &config));
        assert!(eligible(&issue("ABC", "Feature", "In Progress"), &config));
        assert!(!eligible(&issue("CW", "Bug", "Open"), &config));
        assert!(eligible(&issue("ABC", "Task", "Open"), &config));
        assert!(eligible(&issue("ABC", "Improvement", "In Progress"), &config), "ABC-127");
        let only_bugs = { let mut c = config.clone(); c.tracker.eligible_types = vec!["Bug".into()]; c };
        assert!(!eligible(&issue("ABC", "Task", "Open"), &only_bugs));
        assert!(!eligible(&issue("ABC", "Bug", "In Review"), &config));
    }

    #[test]
    fn rejects_unsafe_refs_and_ids() {
        assert!(valid_ref("fix/example-branch"));
        assert!(!valid_ref("../main"));
        assert!(!valid_ref("main; rm -rf /"));
        assert!(valid_issue_id("ABC-561"));
        assert!(!valid_issue_id("../561"));
    }

    #[test]
    fn stop_reasons_round_trip() {
        let (reason, message) = split_reason(&stop(stop_reason::MAGNET_FILES, "x dosyası"));
        assert_eq!(reason, "magnet_files");
        assert_eq!(message, "x dosyası");
        let (reason, message) = split_reason("git push: rejected");
        assert_eq!(reason, "error");
        assert_eq!(message, "git push: rejected");
    }

    // ── Sağlayıcı trait'leri üzerinden uçtan uca akış ─────────────────────────
    // Ağ, anahtar zinciri ve pencere yok: sahte iş takip ve kod barındırma bellekte kayıt tutar; git işlemleri geçici
    // depo ve yerel bare remote'a gerçekten yapılır; arayüz `tauri::test` sahte çalışma zamanıyla sürülür.

    use crate::domain::{ChangeLink, ChangeRequest, CheckRun, CheckCreateError as CreateError, RetryAttempt, TrackerError, WorkItem, StateCategory, IssueKind};
    use crate::providers::{BoxFuture, HostCapabilities, HostKind, TrackerKind};

    #[derive(Default)]
    struct FakeTracker { calls: Mutex<Vec<String>>, items: Vec<WorkItem> }

    impl IssueTracker for FakeTracker {
        fn kind(&self) -> TrackerKind { TrackerKind::YouTrack }
        fn assigned_open(&self) -> BoxFuture<'_, Result<Vec<WorkItem>, TrackerError>> {
            self.calls.lock().unwrap().push("assigned_open".into());
            let items = self.items.clone();
            Box::pin(async move { Ok(items) })
        }
        fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<WorkItem, TrackerError>> {
            Box::pin(async move { self.items.iter().find(|i| i.id == id).cloned().ok_or(TrackerError { kind: crate::domain::TrackerErrorKind::NotFound, message: id.into() }) })
        }
        fn set_state<'a>(&'a self, id: &'a str, state: &'a str) -> BoxFuture<'a, Result<(), TrackerError>> {
            self.calls.lock().unwrap().push(format!("state {} {}", id, state));
            Box::pin(async { Ok(()) })
        }
        fn comment<'a>(&'a self, id: &'a str, markdown: &'a str) -> BoxFuture<'a, Result<(), TrackerError>> {
            self.calls.lock().unwrap().push(format!("comment {} {}", id, markdown));
            Box::pin(async { Ok(()) })
        }
        fn probe(&self) -> BoxFuture<'_, Vec<CheckResult>> { Box::pin(async { Vec::new() }) }
        fn issue_url(&self, id: &str) -> String { format!("https://tracker.test/issue/{}", id) }
        fn valid_issue_id(&self, id: &str) -> bool { valid_issue_id(id) }
    }

    /// Değişiklik isteklerini bellekte tutar; check koşusunun commit'i bare remote'taki dal ucundan okunur.
    struct FakeHost { calls: Mutex<Vec<String>>, changes: Mutex<Vec<ChangeRequest>>, remote: PathBuf }

    impl FakeHost {
        fn note(&self, call: String) { self.calls.lock().unwrap().push(call); }
        fn remote_head(&self, branch: &str) -> Option<String> {
            let out = std::process::Command::new("git").arg("--git-dir").arg(&self.remote).args(["rev-parse", &format!("refs/heads/{}", branch)]).output().ok()?;
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        fn run(&self, sha: &str, status: CiStatus) -> CheckRun {
            CheckRun { id: 900, sha: Some(sha.into()), status, web_url: "https://host.test/p/900".into(), updated_at: String::new() }
        }
        fn current(&self, number: u64) -> Option<ChangeRequest> {
            let mut change = self.changes.lock().unwrap().iter().find(|c| c.number == number).cloned()?;
            let head = self.remote_head(&change.source_branch);
            change.head_sha = head.clone();
            change.diff_head_sha = head.clone();
            change.head_check = head.as_deref().map(|sha| self.run(sha, CiStatus::Success));
            change.head_status = Some(CiStatus::Success);
            change.head_check_sha = head.unwrap_or_default();
            Some(change)
        }
    }

    impl CodeHost for FakeHost {
        fn kind(&self) -> HostKind { HostKind::GitLab }
        fn capabilities(&self) -> HostCapabilities { HostCapabilities { can_retry_single_job: false, can_create_pipeline: false } }
        fn find_open_change<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Option<ChangeRequest>, HostError>> {
            self.note(format!("find_open_change {}", branch));
            let found = self.changes.lock().unwrap().iter().find(|c| c.source_branch == branch).map(|c| c.number);
            Box::pin(async move { Ok(found.and_then(|n| self.current(n))) })
        }
        fn create_change<'a>(&'a self, change: NewChange<'a>) -> BoxFuture<'a, Result<ChangeRequest, HostError>> {
            self.note(format!("create_change {} -> {} | {} | reviewers {:?}", change.source_branch, change.target_branch, change.title, change.reviewer_ids));
            let created = ChangeRequest {
                number: 41, url: "https://host.test/mr/41".into(), state: CrState::Open, head_sha: None, diff_head_sha: None,
                source_branch: change.source_branch.into(), target_branch: change.target_branch.into(), title: change.title.into(),
                description: change.description.into(), mergeable: Mergeable::Clean, has_conflicts: false, head_check: None,
                head_status: None, head_check_sha: String::new(), merge_detail: None,
            };
            self.changes.lock().unwrap().push(created.clone());
            Box::pin(async move { Ok(created) })
        }
        fn update_change_description<'a>(&'a self, number: u64, _description: &'a str) -> BoxFuture<'a, Result<(), HostError>> {
            self.note(format!("update_change_description {}", number));
            Box::pin(async { Ok(()) })
        }
        fn change(&self, number: u64) -> BoxFuture<'_, Result<ChangeRequest, HostError>> {
            self.note(format!("change {}", number));
            Box::pin(async move { self.current(number).ok_or_else(|| providers::host_error_from_message("GitLab HTTP 404 Not Found (/merge_requests): null".into())) })
        }
        fn change_checks(&self, number: u64) -> BoxFuture<'_, Result<Vec<CheckRun>, HostError>> {
            self.note(format!("change_checks {}", number));
            // Liste koşuyu "running" gösterir; izleyici koşunun güncel hâlini `check` ile okuyup başarıyı görür.
            Box::pin(async move { Ok(self.current(number).and_then(|c| c.head_sha).map(|sha| vec![self.run(&sha, CiStatus::Running)]).unwrap_or_default()) })
        }
        fn branch_checks<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Vec<CheckRun>, HostError>> {
            self.note(format!("branch_checks {}", branch));
            Box::pin(async { Ok(Vec::new()) })
        }
        fn check(&self, id: u64) -> BoxFuture<'_, Result<Option<CheckRun>, HostError>> {
            self.note(format!("check {}", id));
            let sha = self.changes.lock().unwrap().first().and_then(|c| self.remote_head(&c.source_branch)).unwrap_or_default();
            Box::pin(async move { Ok(Some(self.run(&sha, CiStatus::Success))) })
        }
        fn check_jobs(&self, id: u64) -> BoxFuture<'_, Result<Vec<CheckJob>, HostError>> { self.note(format!("check_jobs {}", id)); Box::pin(async { Ok(Vec::new()) }) }
        fn job_log(&self, job_id: u64, _max: usize) -> BoxFuture<'_, Result<String, HostError>> { self.note(format!("job_log {}", job_id)); Box::pin(async { Ok(String::new()) }) }
        fn retry_job(&self, job_id: u64) -> BoxFuture<'_, RetryAttempt> {
            self.note(format!("retry_job {}", job_id));
            Box::pin(async move { RetryAttempt { attempt: rules::JobRetry::Rejected { old: job_id, error: "desteklenmiyor".into() }, permission_sticky: false } })
        }
        fn create_change_check(&self, number: u64) -> BoxFuture<'_, Result<CheckRun, CreateError>> {
            self.note(format!("create_change_check {}", number));
            Box::pin(async { Err(CreateError::Other(providers::host_error_from_message("desteklenmiyor".into()))) })
        }
        fn change_links_by_issue(&self) -> BoxFuture<'_, Result<HashMap<String, ChangeLink>, HostError>> { Box::pin(async { Ok(HashMap::new()) }) }
        fn user_name<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String, HostError>> { Box::pin(async move { Ok(format!("user{}", id)) }) }
    }

    fn sh_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn workflow_runs_end_to_end_through_tracker_and_host_traits() {
        let root = std::env::temp_dir().join(format!("slipway-flow-{}", Uuid::new_v4()));
        let (remote, repo, workspaces, data) = (root.join("remote.git"), root.join("repo"), root.join("ws"), root.join("data"));
        for dir in [&remote, &repo, &workspaces, &data] { fs::create_dir_all(dir).unwrap(); }
        sh_git(&remote, &["init", "--bare", "-q", "-b", "master"]);
        sh_git(&repo, &["init", "-q", "-b", "master"]);
        for (key, value) in [("user.name", "Slipway Test"), ("user.email", "slipway@test.local"), ("commit.gpgsign", "false")] { sh_git(&repo, &["config", key, value]); }
        fs::write(repo.join("README.md"), "taban\n").unwrap();
        sh_git(&repo, &["add", "README.md"]);
        sh_git(&repo, &["commit", "-q", "-m", "taban"]);
        sh_git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
        sh_git(&repo, &["push", "-q", "origin", "master"]);

        let mut config = Config::default();
        config.workspace.repo_path = repo.to_string_lossy().into();
        config.workspace.workspace_root = workspaces.to_string_lossy().into();
        config.flow.require_mr_approval = false;
        config.workspace.author_name = "Slipway Test".into();
        config.workspace.author_email = "slipway@test.local".into();
        config.tracker.project = "ABC".into();
        config.host.reviewers = vec!["7".into()];
        config.host.assignees = vec!["8".into()];

        let tracker = Arc::new(FakeTracker { items: vec![WorkItem {
            id: "ABC-1".into(), title: "Özellik ekle".into(), description: "Kabul ölçütleri:\n- dosya eklenir".into(), project: "ABC".into(),
            kind: IssueKind::Feature, state: "Open".into(), state_category: StateCategory::Open, url: "https://tracker.test/issue/ABC-1".into(),
            updated_ms: 1, comments: Vec::new(), open_dependencies: Vec::new(),
        }], ..Default::default() });
        let host = Arc::new(FakeHost { calls: Mutex::new(Vec::new()), changes: Mutex::new(Vec::new()), remote: remote.clone() });

        let mut job: Job = serde_json::from_str(r#"{"id":"j1","issue_id":"ABC-1","title":"Özellik ekle","branch":"feature/ABC-1-ozellik","base_branch":"master","worktree":"","status":"queued","message":"m","logs":[],"mr_url":null,"mr_iid":null,"ci_status":null,"session_id":"","created_at":"c","updated_at":"u"}"#).unwrap();
        job.ci_round = 0;
        let mut core = test_core(vec![job]);
        core.data_dir = data.clone();
        *core.config.lock().unwrap() = config.clone();
        core.providers.inject(tracker.clone(), host.clone());
        let core = Arc::new(core);
        let app = tauri::test::mock_app();
        let app = app.handle().clone();

        // 1. İş alınır: sağlayıcıdan gelen iş uygun sayılır ve listeye girer.
        let issues = fetch_issues(&core, &config).await.unwrap();
        assert_eq!(issues.len(), 1);
        assert!(eligible(&issues[0], &config), "{} {} {}", issues[0].project, issues[0].kind, issues[0].state);
        *core.issues.lock().unwrap() = issues.clone();

        // 2. Hazırlık: açık MR aranır, worktree remote'tan açılır, iş In Progress'e alınır.
        let cancel = AtomicBool::new(false);
        prepare(&app, &core, "j1", &issues[0], &config, &cancel).await.unwrap();
        assert!(tracker.calls.lock().unwrap().contains(&"state ABC-1 In Progress".to_string()), "{:?}", tracker.calls.lock().unwrap());
        let worktree = PathBuf::from(job_copy(&core, "j1").unwrap().worktree);
        assert_eq!(sh_git(&worktree, &["branch", "--show-current"]), "feature/ABC-1-ozellik");

        // 3. Ajan turunun çıktısı: dosya ve rapor; yerel kontrol ve inceleme bu ağaç için geçmiş sayılır.
        fs::write(worktree.join("feature.txt"), "yeni özellik\n").unwrap();
        let tree = worktree_tree(&worktree).await;
        with_job(&core, "j1", |job| {
            job.report = Some(ClaudeReport { status: "done".into(), files: vec!["feature.txt".into()],
                commit_title: "feat(ozellik): yeni dosya eklendi (ABC-1)".into(), commit_body: "Neden: test.".into(), ..Default::default() });
            job.checks = Some(CheckSummary { ok: true, ok_strict: true, ..Default::default() });
            job.checks_tree = tree.clone();
            job.reviewed_tree = tree.clone();
        });

        // 4. Stage → Commit → SyncBase → Push → MR → pipeline izleme → Done, yalnız trait'ler üzerinden.
        let outcome = tokio::time::timeout(Duration::from_secs(60), run_workflow(&app, &core, "j1", Phase::Stage, &cancel)).await
            .expect("akış takıldı");
        let job = job_copy(&core, "j1").unwrap();
        assert!(outcome.is_ok(), "{:?}\n{}", outcome, job.logs.join("\n"));
        assert_eq!(job.status, "done", "{}", job.logs.join("\n"));
        assert_eq!(job.mr_iid, Some(41));
        assert_eq!(job.ci_status.as_deref(), Some("success"));

        // Commit bare remote'a gitti ve MR'ın başı o commit.
        let local = sh_git(&worktree, &["rev-parse", "HEAD"]);
        assert_eq!(host.remote_head("feature/ABC-1-ozellik").as_deref(), Some(local.as_str()));
        assert!(sh_git(&worktree, &["log", "-1", "--format=%B"]).contains("Refs ABC-1."));

        let host_calls = host.calls.lock().unwrap().clone();
        let position = |prefix: &str| host_calls.iter().position(|c| c.starts_with(prefix)).unwrap_or_else(|| panic!("{} yok: {:?}", prefix, host_calls));
        assert!(host_calls.iter().any(|c| c == "create_change feature/ABC-1-ozellik -> master | feat(ozellik): yeni dosya eklendi (ABC-1) | reviewers [\"7\"]"), "{:?}", host_calls);
        assert!(position("find_open_change") < position("create_change"));
        assert!(position("create_change") < position("change_checks 41"));
        assert!(position("change_checks 41") < position("check 900"));
        assert!(!host_calls.iter().any(|c| c.starts_with("retry_job") || c.starts_with("create_change_check")), "yeşil pipeline yeniden koşturulmaz");
        let tracker_calls = tracker.calls.lock().unwrap().clone();
        assert!(tracker_calls.contains(&"comment ABC-1 Merge request açıldı: https://host.test/mr/41".to_string()), "{:?}", tracker_calls);
        let _ = fs::remove_dir_all(&root);
    }

    /// Aynı akış gerçek GitHub istemcisiyle, sahte GitHub sunucusuna karşı: PR aranır ve açılır, inceleyen/atanan
    /// eklenir, PR başının Actions koşusu izlenir ve iş biter. Metinler PR/# gösterimini kullanır.
    #[tokio::test]
    async fn workflow_opens_pull_request_and_watches_github_checks() {
        use crate::github::fake::{serve, Req, Resp};
        let root = std::env::temp_dir().join(format!("slipway-gh-flow-{}", Uuid::new_v4()));
        let (remote, repo, workspaces, data) = (root.join("remote.git"), root.join("repo"), root.join("ws"), root.join("data"));
        for dir in [&remote, &repo, &workspaces, &data] { fs::create_dir_all(dir).unwrap(); }
        sh_git(&remote, &["init", "--bare", "-q", "-b", "master"]);
        sh_git(&repo, &["init", "-q", "-b", "master"]);
        for (key, value) in [("user.name", "Slipway Test"), ("user.email", "slipway@test.local"), ("commit.gpgsign", "false")] { sh_git(&repo, &["config", key, value]); }
        fs::write(repo.join("README.md"), "taban\n").unwrap();
        sh_git(&repo, &["add", "README.md"]);
        sh_git(&repo, &["commit", "-q", "-m", "taban"]);
        sh_git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
        sh_git(&repo, &["push", "-q", "origin", "master"]);

        let branch = "feature/ABC-1-ozellik";
        let created = Arc::new(AtomicBool::new(false));
        let (opened, bare) = (created.clone(), remote.clone());
        let api = serve(Arc::new(move |req: &Req, _: &str| {
            let head = std::process::Command::new("git").arg("--git-dir").arg(&bare).args(["rev-parse", &format!("refs/heads/{}", branch)]).output().ok()
                .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            let pr = json!({"number": 41, "html_url": "https://github.test/acme/shop/pull/41", "state": "open", "merged": false, "merged_at": null,
                "title": "feat(ozellik): yeni dosya eklendi (ABC-1)", "body": "", "mergeable": true, "mergeable_state": "clean",
                "head": {"ref": branch, "sha": head}, "base": {"ref": "master"}});
            let run = json!({"id": 900, "name": "CI", "head_branch": branch, "head_sha": head, "status": "completed", "conclusion": "success",
                "html_url": "https://github.test/acme/shop/actions/runs/900", "updated_at": "2026-11-25T10:00:00Z"});
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/repos/acme/shop/pulls") => Resp::json(200, if opened.load(Ordering::SeqCst) { json!([pr]) } else { json!([]) }),
                ("POST", "/repos/acme/shop/pulls") => { opened.store(true, Ordering::SeqCst); Resp::json(201, pr) }
                ("POST", "/repos/acme/shop/pulls/41/requested_reviewers") | ("POST", "/repos/acme/shop/issues/41/assignees") => Resp::json(201, json!({})),
                ("GET", "/repos/acme/shop/pulls/41") | ("PATCH", "/repos/acme/shop/pulls/41") => Resp::json(200, pr),
                ("GET", "/repos/acme/shop/actions/runs") => Resp::json(200, json!({"total_count": 1, "workflow_runs": [run]})),
                ("GET", "/repos/acme/shop/actions/runs/900") => Resp::json(200, run),
                ("GET", p) if p.starts_with("/repos/acme/shop/commits/") => Resp::json(200, json!({"total_count": 0, "check_runs": []})),
                _ => Resp::json(404, json!({"message": "Not Found"})),
            }
        })).await;

        let mut config = Config::default();
        config.workspace.repo_path = repo.to_string_lossy().into();
        config.workspace.workspace_root = workspaces.to_string_lossy().into();
        config.flow.require_mr_approval = false;
        config.workspace.author_name = "Slipway Test".into();
        config.workspace.author_email = "slipway@test.local".into();
        config.host.kind = HostKind::GitHub;
        config.host.url = "https://github.test".into();
        config.host.repo = "acme/shop".into();
        config.host.reviewers = vec!["octocat".into()];
        config.host.assignees = vec!["bob-dev".into()];

        let tracker = Arc::new(FakeTracker { items: vec![WorkItem {
            id: "ABC-1".into(), title: "Özellik ekle".into(), description: "Kabul ölçütleri:\n- dosya eklenir".into(), project: "ABC".into(),
            kind: IssueKind::Feature, state: "Open".into(), state_category: StateCategory::Open, url: "https://tracker.test/issue/ABC-1".into(),
            updated_ms: 1, comments: Vec::new(), open_dependencies: Vec::new(),
        }], ..Default::default() });
        let host = Arc::new(crate::github::GitHub::with_endpoints(reqwest::Client::new(), api.base.clone(), "https://github.test".into(), "acme/shop", "fake".into()));

        let mut job: Job = serde_json::from_str(r#"{"id":"j1","issue_id":"ABC-1","title":"Özellik ekle","branch":"feature/ABC-1-ozellik","base_branch":"master","worktree":"","status":"queued","message":"m","logs":[],"mr_url":null,"mr_iid":null,"ci_status":null,"session_id":"","created_at":"c","updated_at":"u"}"#).unwrap();
        job.ci_round = 0;
        let mut core = test_core(vec![job]);
        core.data_dir = data.clone();
        *core.config.lock().unwrap() = config.clone();
        core.providers.inject(tracker.clone(), host);
        let core = Arc::new(core);
        let app = tauri::test::mock_app();
        let app = app.handle().clone();

        let issues = fetch_issues(&core, &config).await.unwrap();
        *core.issues.lock().unwrap() = issues.clone();
        let cancel = AtomicBool::new(false);
        prepare(&app, &core, "j1", &issues[0], &config, &cancel).await.unwrap();
        let worktree = PathBuf::from(job_copy(&core, "j1").unwrap().worktree);
        fs::write(worktree.join("feature.txt"), "yeni özellik\n").unwrap();
        let tree = worktree_tree(&worktree).await;
        with_job(&core, "j1", |job| {
            job.report = Some(ClaudeReport { status: "done".into(), files: vec!["feature.txt".into()],
                commit_title: "feat(ozellik): yeni dosya eklendi (ABC-1)".into(), commit_body: "Neden: test.".into(), ..Default::default() });
            job.checks = Some(CheckSummary { ok: true, ok_strict: true, ..Default::default() });
            job.checks_tree = tree.clone();
            job.reviewed_tree = tree.clone();
        });

        let outcome = tokio::time::timeout(Duration::from_secs(60), run_workflow(&app, &core, "j1", Phase::Stage, &cancel)).await.expect("akış takıldı");
        let job = job_copy(&core, "j1").unwrap();
        assert!(outcome.is_ok(), "{:?}\n{}", outcome, job.logs.join("\n"));
        assert_eq!(job.status, "done", "{}", job.logs.join("\n"));
        assert_eq!(job.mr_iid, Some(41));
        assert_eq!(job.mr_url.as_deref(), Some("https://github.test/acme/shop/pull/41"));
        assert_eq!(job.ci_status.as_deref(), Some("success"));
        assert_eq!(job.pipeline.as_ref().map(|p| p.id), Some(900));
        assert!(job.logs.iter().any(|l| l == "PR açıldı: #41 https://github.test/acme/shop/pull/41"), "{}", job.logs.join("\n"));

        let calls = api.calls();
        let position = |call: &str| calls.iter().position(|c| c == call).unwrap_or_else(|| panic!("{} yok: {:?}", call, calls));
        assert!(position("GET /repos/acme/shop/pulls") < position("POST /repos/acme/shop/pulls"));
        assert!(position("POST /repos/acme/shop/pulls") < position("GET /repos/acme/shop/actions/runs"));
        let post = api.find("POST", "/repos/acme/shop/pulls").unwrap();
        assert_eq!((post.json()["head"].as_str(), post.json()["base"].as_str()), (Some(branch), Some("master")));
        assert_eq!(post.json()["title"], "feat(ozellik): yeni dosya eklendi (ABC-1)");
        assert_eq!(api.find("POST", "/repos/acme/shop/pulls/41/requested_reviewers").unwrap().json()["reviewers"], json!(["octocat"]));
        assert_eq!(api.find("POST", "/repos/acme/shop/issues/41/assignees").unwrap().json()["assignees"], json!(["bob-dev"]));
        assert!(!calls.iter().any(|c| c.contains("rerun")), "yeşil koşu yeniden çalıştırılmaz: {:?}", calls);
        let tracker_calls = tracker.calls.lock().unwrap().clone();
        assert!(tracker_calls.contains(&"comment ABC-1 Pull request açıldı: https://github.test/acme/shop/pull/41".to_string()), "{:?}", tracker_calls);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_kind_texts_keep_gitlab_wording() {
        assert_eq!(HostKind::GitLab.change_label(12), "MR !12");
        assert_eq!(HostKind::GitHub.change_label(12), "PR #12");
        assert_eq!(HostKind::GitLab.change_title(), "Merge request");
        let gitlab = providers::check_rerun_denied_message(HostKind::GitLab, 403, "x", "https://gl/p/1");
        assert_eq!(gitlab, rules::pipeline_no_permission_message(403, "x", "https://gl/p/1"));
        let github = providers::check_rerun_denied_message(HostKind::GitHub, 403, "Resource not accessible", "https://github.test/r/1");
        assert!(github.contains("GitHub") && github.contains("https://github.test/r/1") && !github.contains("GitLab"), "{}", github);
        let config: Config = serde_json::from_value(json!({"host": {"kind": "github", "repo": "acme/shop"}})).unwrap();
        assert_eq!(config.host.kind, HostKind::GitHub);
        assert_eq!(serde_json::to_value(HostKind::GitHub).unwrap(), json!("github"));
    }
}
