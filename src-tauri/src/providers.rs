//! Sağlayıcı sınırı: iş takip (`IssueTracker`) ve kod barındırma (`CodeHost`) trait'leri ve tek kurulum yeri.
//! Akış kodu yalnız bu trait'leri görür; somut istemciler (YouTrack, GitLab, GitHub) yalnız `build_*` içinde kurulur.

use crate::domain::*;
use crate::model::{CheckResult, Config};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

/// `dyn` uyumlu async trait yöntemleri için kutulu gelecek (async-trait çevrimdışı kullanılamıyor).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// Sağlayıcı türleri ayar şemasındadır (`tracker.kind`, `host.kind`); fabrikalar türe göre somut istemciyi kurar.
// Tek iş okuma/bağlantı yöntemleri bugün akışta kullanılmıyor; sözleşmenin parçası oldukları için şimdiden trait'te.
pub use crate::model::{HostKind, TrackerKind};

#[allow(dead_code)]
pub trait IssueTracker: Send + Sync {
    fn kind(&self) -> TrackerKind;
    /// Bana atanmış işler (kapalılar da gelebilir; uygunluk kararı akışta verilir).
    fn assigned_open(&self) -> BoxFuture<'_, Result<Vec<WorkItem>, TrackerError>>;
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<WorkItem, TrackerError>>;
    fn set_state<'a>(&'a self, id: &'a str, state: &'a str) -> BoxFuture<'a, Result<(), TrackerError>>;
    fn comment<'a>(&'a self, id: &'a str, markdown: &'a str) -> BoxFuture<'a, Result<(), TrackerError>>;
    /// Bağlantı denetimi satırları (ayarlar ekranı).
    fn probe(&self) -> BoxFuture<'_, Vec<CheckResult>>;
    fn issue_url(&self, id: &str) -> String;
    fn valid_issue_id(&self, id: &str) -> bool;
}

/// Sağlayıcılar arasındaki yetenek farkları; akış desteklenmeyen yolu denemeden yedeğe geçer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostCapabilities {
    /// Tek bir düşen job yeniden koşturulabilir (yoksa tam pipeline/check yeniden başlatılır).
    pub can_retry_single_job: bool,
    /// Değişiklik isteği için elle yeni pipeline/check başlatılabilir.
    pub can_create_pipeline: bool,
}

/// Yeni değişiklik isteği (MR/PR) için gereken her şey; sağlayıcı ayarlardan kendisi okumaz.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewChange<'a> {
    pub source_branch: &'a str,
    pub target_branch: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    /// Sağlayıcının kullanıcı kimlikleri (GitLab'da sayısal kimlik metni).
    pub reviewer_ids: &'a [String],
    pub assignee_ids: &'a [String],
    pub remove_source_branch: bool,
    pub squash: bool,
}

#[allow(dead_code)]
pub trait CodeHost: Send + Sync {
    fn kind(&self) -> HostKind;
    fn capabilities(&self) -> HostCapabilities;
    fn find_open_change<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Option<ChangeRequest>, HostError>>;
    fn create_change<'a>(&'a self, change: NewChange<'a>) -> BoxFuture<'a, Result<ChangeRequest, HostError>>;
    fn update_change_description<'a>(&'a self, number: u64, description: &'a str) -> BoxFuture<'a, Result<(), HostError>>;
    fn change(&self, number: u64) -> BoxFuture<'_, Result<ChangeRequest, HostError>>;
    /// Değişiklik isteğinin check koşuları (yeni→eski).
    fn change_checks(&self, number: u64) -> BoxFuture<'_, Result<Vec<CheckRun>, HostError>>;
    /// Bir dalın son check koşuları (yeni→eski).
    fn branch_checks<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Vec<CheckRun>, HostError>>;
    fn check(&self, id: u64) -> BoxFuture<'_, Result<Option<CheckRun>, HostError>>;
    fn check_jobs(&self, id: u64) -> BoxFuture<'_, Result<Vec<CheckJob>, HostError>>;
    fn job_log(&self, job_id: u64, max_chars: usize) -> BoxFuture<'_, Result<String, HostError>>;
    fn retry_job(&self, job_id: u64) -> BoxFuture<'_, RetryAttempt>;
    fn create_change_check(&self, number: u64) -> BoxFuture<'_, Result<CheckRun, CheckCreateError>>;
    /// İş kimliği → değişiklik isteği bağlantısı (Slipway dışında açılanlar dahil).
    fn change_links_by_issue(&self) -> BoxFuture<'_, Result<HashMap<String, ChangeLink>, HostError>>;
    fn user_name<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String, HostError>>;
    /// Birleştirme ayarlarının (squash, kaynak dalı silme) sağlayıcıda nasıl uygulandığına dair denetim satırı.
    /// GitLab bunları MR açılışında uygular (satır yok); GitHub'da birleştirme sırasında depo ayarı geçerlidir.
    fn merge_settings_note(&self, _squash: bool, _delete_source_branch: bool) -> BoxFuture<'_, Option<CheckResult>> { Box::pin(async { None }) }
}

/// Kullanıcıya giden metinlerde sağlayıcı adı ve değişiklik isteği gösterimi. GitLab metinleri eskisiyle aynıdır.
impl HostKind {
    pub fn label(self) -> &'static str {
        match self { HostKind::GitLab => "GitLab", HostKind::GitHub => "GitHub" }
    }
    /// Kısa ad: "MR" ya da "PR".
    pub fn change_abbr(self) -> &'static str {
        match self { HostKind::GitLab => "MR", HostKind::GitHub => "PR" }
    }
    /// Numara gösterimi: "!12" ya da "#12".
    pub fn change_ref(self, number: u64) -> String {
        match self { HostKind::GitLab => format!("!{}", number), HostKind::GitHub => format!("#{}", number) }
    }
    /// "MR !12" ya da "PR #12".
    pub fn change_label(self, number: u64) -> String { format!("{} {}", self.change_abbr(), self.change_ref(number)) }
    /// İş takip yorumunda değişiklik isteğinin adı.
    pub fn change_title(self) -> &'static str {
        match self { HostKind::GitLab => "Merge request", HostKind::GitHub => "Pull request" }
    }
}

/// Check/pipeline yeniden koşturma yetki reddinde kullanıcıya gösterilen durma metni.
pub fn check_rerun_denied_message(kind: HostKind, status: u16, body: &str, web_url: &str) -> String {
    match kind {
        HostKind::GitLab => crate::rules::pipeline_no_permission_message(status, body, web_url),
        HostKind::GitHub => {
            let detail: String = body.trim().chars().take(200).collect();
            let suffix = format!(" (GitHub yanıtı: {} {})", status, detail);
            if status == 401 {
                format!("GitHub belirteci geçersiz ya da süresi dolmuş (401). Ayarlar'dan belirteci yenileyin, sonra \"Kaldığı yerden devam et\".{}", suffix)
            } else {
                format!("GitHub belirtecinin Actions yazma izni yok. Düşen işleri GitHub'da elle yeniden çalıştırın (Re-run failed jobs), sonra \"Kaldığı yerden devam et\". Koşu: {}{}", web_url, suffix)
            }
        }
    }
}

// ── Tek kurulum yeri ──────────────────────────────────────────────────────

pub fn build_tracker(client: &reqwest::Client, config: &Config) -> Result<Arc<dyn IssueTracker>, String> {
    saved_tracker_token_allowed(config)?;
    build_tracker_with(client, config, tracker_token()?)
}

/// Belirteci kasadan değil çağırandan alan kurulum (kurulum sihirbazında kaydetmeden bağlantı denemek için).
pub fn build_tracker_with(client: &reqwest::Client, config: &Config, token: String) -> Result<Arc<dyn IssueTracker>, String> {
    match config.tracker.kind {
        TrackerKind::YouTrack => Ok(Arc::new(crate::youtrack::YouTrack::new(client.clone(), &config.tracker.url, token).with_query(&config.tracker.query))),
        TrackerKind::JiraCloud => {
            if !config.tracker.email.contains('@') { return Err("Jira Cloud için hesap e-postası gerekli.".into()); }
            Ok(Arc::new(crate::jira::Jira::cloud(client.clone(), &config.tracker.url, &config.tracker.email, token)
                .with_query(&config.tracker.query).with_project(&config.tracker.project)))
        }
        TrackerKind::JiraDc => Ok(Arc::new(crate::jira::Jira::data_center(client.clone(), &config.tracker.url, token)
            .with_query(&config.tracker.query).with_project(&config.tracker.project))),
    }
}

pub fn build_host(client: &reqwest::Client, config: &Config) -> Result<Arc<dyn CodeHost>, String> {
    saved_host_token_allowed(config)?;
    build_host_with(client, config, host_token()?)
}

/// `build_tracker_with` gibi: belirteç çağırandan gelir.
pub fn build_host_with(client: &reqwest::Client, config: &Config, token: String) -> Result<Arc<dyn CodeHost>, String> {
    match config.host.kind {
        HostKind::GitLab => Ok(Arc::new(crate::gitlab::GitLab::new(client.clone(), config, token))),
        HostKind::GitHub => Ok(Arc::new(crate::github::GitHub::new(client.clone(), config, token))),
    }
}

// ── Belirteç bağı ─────────────────────────────────────────────────────────
//
// Kasadaki belirteç kaydedildiği (tür, kanonik köken = şema+host+port) ile bağlanır ve yalnız oraya gider. Arayüzden
// gelen adres ya da tür değişirse kasadaki belirteç kullanılmaz; kullanıcı belirteci yeniden girer. Bağ config.json'da
// (`tracker.token_origin`, `host.token_origin`) durur; belirtecin kendisi yazılmaz.

pub const TOKEN_REBIND_ERROR: &str = "Adres değişti; belirteci yeniden girin.";

/// `https://Ornek.com/yol` → `https://ornek.com:443`. Yalnız http/https; kullanıcı bilgisi içeren adres reddedilir.
pub fn canonical_origin(url: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|e| format!("Geçersiz adres ({url}): {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") { return Err(format!("Adres http ya da https olmalı: {url}")); }
    if !parsed.username().is_empty() || parsed.password().is_some() { return Err(format!("Adres kullanıcı bilgisi içermemeli: {url}")); }
    let host = parsed.host_str().ok_or_else(|| format!("Adreste sunucu yok: {url}"))?;
    let port = parsed.port_or_known_default().ok_or_else(|| format!("Adreste kapı yok: {url}"))?;
    Ok(format!("{}://{}:{}", parsed.scheme(), host.to_ascii_lowercase(), port))
}

fn kind_name<T: serde::Serialize>(kind: &T) -> String {
    serde_json::to_value(kind).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// Bağ değeri: `"<tür> <köken>"`, ör. `gitlab https://gitlab.example.com:443`.
pub fn token_binding<T: serde::Serialize>(kind: &T, url: &str) -> Result<String, String> {
    Ok(format!("{} {}", kind_name(kind), canonical_origin(url)?))
}

/// Kasadaki belirteç bu (tür, adres) için kullanılabilir mi. Bağ yoksa (yeni kurulum) ya da farklıysa hayır.
pub fn binding_matches<T: serde::Serialize>(bound: &str, kind: &T, url: &str) -> bool {
    !bound.trim().is_empty() && token_binding(kind, url).is_ok_and(|b| b == bound.trim())
}

pub fn saved_tracker_token_allowed(config: &Config) -> Result<(), String> {
    if binding_matches(&config.tracker.token_origin, &config.tracker.kind, &config.tracker.url) { Ok(()) } else { Err(TOKEN_REBIND_ERROR.into()) }
}

pub fn saved_host_token_allowed(config: &Config) -> Result<(), String> {
    if binding_matches(&config.host.token_origin, &config.host.kind, &config.host.url) { Ok(()) } else { Err(TOKEN_REBIND_ERROR.into()) }
}

/// Göç: bağ kaydı olmayan mevcut kurulumda ilk okumada kayıtlı (tür, köken) ile bağlanır. Değişen bir şey olduysa true.
pub fn bind_tokens_if_missing(config: &mut Config) -> bool {
    let mut changed = false;
    if config.tracker.token_origin.trim().is_empty() {
        if let Ok(b) = token_binding(&config.tracker.kind, &config.tracker.url) { config.tracker.token_origin = b; changed = true; }
    }
    if config.host.token_origin.trim().is_empty() {
        if let Ok(b) = token_binding(&config.host.kind, &config.host.url) { config.host.token_origin = b; changed = true; }
    }
    changed
}

/// Ayar kaydında bağın karar yeri. `typed`: kullanıcı bu kayıtta belirteç girdi mi. Girdiyse yeni (tür, köken)'e bağlanır;
/// girmediyse eski bağ kalır ve yeni hedef ondan farklıysa kayıt reddedilir (eski belirteç yeni sunucuya gitmesin).
pub fn next_binding<T: serde::Serialize>(previous: &str, kind: &T, url: &str, typed: bool) -> Result<String, String> {
    let wanted = token_binding(kind, url)?;
    if typed || previous.trim() == wanted { return Ok(wanted); }
    Err(TOKEN_REBIND_ERROR.into())
}

// ── Yönlendirme ───────────────────────────────────────────────────────────

/// Paylaşılan HTTP istemcisinin yönlendirme politikası: şema, host ya da kapı değişirse yönlendirme izlenmez, 3xx
/// yanıtı çağırana döner. reqwest başka host'a giderken yalnız Authorization/Cookie/Proxy-Authorization'ı siler;
/// GitLab `PRIVATE-TOKEN` başlığı taşınırdı. Aynı kökende en çok 10 adım izlenir. GitHub job logu (başka host'taki
/// indirme adresi) `github::job_logs` içinde belirteçsiz elle izlenir.
pub fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 { return attempt.error("çok fazla yönlendirme"); }
        let same = attempt.previous().last().is_some_and(|prev| same_origin(prev, attempt.url()));
        if same { attempt.follow() } else { attempt.stop() }
    })
}

pub fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

// ── Belirteç kasası ──────────────────────────────────────────────────────
//
// Anahtar adları sağlayıcıdan bağımsızdır: `tracker` ve `host`; belirteçler `dev.slipway.app` servisindedir.
// Eski kurulumlar `youtrack`/`gitlab` adıyla yazdı: yeni ad yoksa eski ad okunur ve bulunan değer yeni adla
// kopyalanır. Eski kayıt silinmez.

pub const TRACKER_SECRET: &str = "tracker";
pub const HOST_SECRET: &str = "host";
pub const LEGACY_TRACKER_SECRET: &str = "youtrack";
pub const LEGACY_HOST_SECRET: &str = "gitlab";

/// Belirteç deposu; uygulamada işletim sistemi anahtarlığı, testlerde bellek içi sahte depo.
pub trait SecretStore {
    /// Güncel servisteki kayıt.
    fn get(&self, name: &str) -> Result<String, String>;
    /// Güncel servise yazar.
    fn set(&self, name: &str, value: &str) -> Result<(), String>;
}

/// İşletim sistemi anahtarlığı (servis `dev.slipway.app`).
pub struct Keyring;

impl SecretStore for Keyring {
    fn get(&self, name: &str) -> Result<String, String> { crate::secret(name) }
    fn set(&self, name: &str, value: &str) -> Result<(), String> { crate::put_secret(name, value) }
}

/// `name` güncel serviste yoksa (ya da boşsa) eski ad okunur, bulunan değer `name` adıyla kopyalanır; kopyalama
/// düşse de değer döner, eski kayıt kalır.
pub fn read_secret_migrating(store: &dyn SecretStore, name: &str, legacy: &str) -> Result<String, String> {
    let current = store.get(name);
    if let Ok(value) = &current { if !value.is_empty() { return current; } }
    let found = store.get(legacy).ok().filter(|v| !v.is_empty());
    let value = found.ok_or_else(|| current.err().unwrap_or_else(|| "Belirteç boş.".into()))?;
    if let Err(error) = store.set(name, &value) { eprintln!("Belirteç yeni ada ({name}) kopyalanamadı: {error}"); }
    Ok(value)
}

pub fn tracker_token() -> Result<String, String> { read_secret_migrating(&Keyring, TRACKER_SECRET, LEGACY_TRACKER_SECRET) }
pub fn save_tracker_token(value: &str) -> Result<(), String> { Keyring.set(TRACKER_SECRET, value) }
pub fn host_token() -> Result<String, String> { read_secret_migrating(&Keyring, HOST_SECRET, LEGACY_HOST_SECRET) }
pub fn save_host_token(value: &str) -> Result<(), String> { Keyring.set(HOST_SECRET, value) }

/// Belirteç gerektirmeyen iş bağlantısı (iş listesinde henüz olmayan kayıtlar için).
pub fn issue_url(config: &Config, id: &str) -> String {
    match config.tracker.kind {
        TrackerKind::YouTrack => format!("{}/issue/{}", config.tracker.url, id),
        TrackerKind::JiraCloud | TrackerKind::JiraDc => format!("{}/browse/{}", config.tracker.url, id),
    }
}

/// Akışta biriken okuma hatası metnini sağlayıcının hata sınıflandırmasıyla `HostError`'a çevirir.
#[cfg(test)]
pub fn host_error_from_message(message: String) -> HostError { crate::gitlab::host_error(message) }

/// Kurulmuş sağlayıcıların önbelleği. Belirteç okunamazsa önbelleğe hata yazılmaz; sonraki kullanım yeniden dener
/// (eskiden her kullanımda anahtar zinciri okunuyordu). Ayar kaydı önbelleği boşaltır, sonraki kullanım yeniden kurar.
#[derive(Default)]
pub struct Providers {
    tracker: Mutex<Option<Arc<dyn IssueTracker>>>,
    host: Mutex<Option<Arc<dyn CodeHost>>>,
}

impl Providers {
    pub fn tracker(&self, client: &reqwest::Client, config: &Config) -> Result<Arc<dyn IssueTracker>, String> {
        if let Some(tracker) = self.tracker.lock().unwrap().clone() { return Ok(tracker); }
        let built = build_tracker(client, config)?;
        Ok(self.tracker.lock().unwrap().get_or_insert(built).clone())
    }

    pub fn host(&self, client: &reqwest::Client, config: &Config) -> Result<Arc<dyn CodeHost>, String> {
        if let Some(host) = self.host.lock().unwrap().clone() { return Ok(host); }
        let built = build_host(client, config)?;
        Ok(self.host.lock().unwrap().get_or_insert(built).clone())
    }

    /// Ayarlar ya da belirteçler değişti: sonraki kullanım güncel ayarla yeniden kurar.
    pub fn reset(&self) {
        *self.tracker.lock().unwrap() = None;
        *self.host.lock().unwrap() = None;
    }

    #[cfg(test)]
    pub fn inject(&self, tracker: Arc<dyn IssueTracker>, host: Arc<dyn CodeHost>) {
        *self.tracker.lock().unwrap() = Some(tracker);
        *self.host.lock().unwrap() = Some(host);
    }
}

#[cfg(test)]
mod secret_tests {
    use super::*;
    use std::cell::RefCell;

    /// Bellek içi kasa; gerçek anahtarlığa dokunulmaz.
    #[derive(Default)]
    struct FakeStore { items: RefCell<HashMap<String, String>>, fail_set: bool }
    impl SecretStore for FakeStore {
        fn get(&self, name: &str) -> Result<String, String> { self.items.borrow().get(name).cloned().ok_or_else(|| format!("{name} yok")) }
        fn set(&self, name: &str, value: &str) -> Result<(), String> {
            if self.fail_set { return Err("yazılamadı".into()); }
            self.items.borrow_mut().insert(name.into(), value.into());
            Ok(())
        }
    }

    #[test]
    fn legacy_token_is_copied_to_new_name_and_kept() {
        let store = FakeStore::default();
        store.set(LEGACY_TRACKER_SECRET, "eski-yt").unwrap();
        store.set(LEGACY_HOST_SECRET, "eski-gl").unwrap();
        assert_eq!(read_secret_migrating(&store, TRACKER_SECRET, LEGACY_TRACKER_SECRET).unwrap(), "eski-yt");
        assert_eq!(read_secret_migrating(&store, HOST_SECRET, LEGACY_HOST_SECRET).unwrap(), "eski-gl");
        let items = store.items.borrow().clone();
        assert_eq!(items.get("tracker").map(String::as_str), Some("eski-yt"));
        assert_eq!(items.get("host").map(String::as_str), Some("eski-gl"));
        assert_eq!(items.get("youtrack").map(String::as_str), Some("eski-yt"), "eski kayıt silinmez");
        assert_eq!(items.get("gitlab").map(String::as_str), Some("eski-gl"), "eski kayıt silinmez");
    }

    #[test]
    fn new_token_wins_and_missing_both_is_error() {
        let store = FakeStore::default();
        store.set(TRACKER_SECRET, "yeni").unwrap();
        store.set(LEGACY_TRACKER_SECRET, "eski").unwrap();
        assert_eq!(read_secret_migrating(&store, TRACKER_SECRET, LEGACY_TRACKER_SECRET).unwrap(), "yeni");
        assert_eq!(store.items.borrow().get("youtrack").map(String::as_str), Some("eski"));
        // Boş yeni kayıt eski adla doldurulur.
        store.set(HOST_SECRET, "").unwrap();
        store.set(LEGACY_HOST_SECRET, "eski-gl").unwrap();
        assert_eq!(read_secret_migrating(&store, HOST_SECRET, LEGACY_HOST_SECRET).unwrap(), "eski-gl");
        assert_eq!(store.items.borrow().get("host").map(String::as_str), Some("eski-gl"));
        assert!(read_secret_migrating(&FakeStore::default(), TRACKER_SECRET, LEGACY_TRACKER_SECRET).is_err());
    }

    #[test]
    fn copy_failure_still_returns_legacy_token() {
        let store = FakeStore { fail_set: true, ..Default::default() };
        store.items.borrow_mut().insert(LEGACY_HOST_SECRET.into(), "eski-gl".into());
        assert_eq!(read_secret_migrating(&store, HOST_SECRET, LEGACY_HOST_SECRET).unwrap(), "eski-gl");
        assert!(!store.items.borrow().contains_key("host"));
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    #[test]
    fn canonical_origin_is_scheme_host_port() {
        assert_eq!(canonical_origin("https://GitLab.Example.com/api/").unwrap(), "https://gitlab.example.com:443");
        assert_eq!(canonical_origin("http://h:8080").unwrap(), "http://h:8080");
        assert!(canonical_origin("ftp://h").is_err() && canonical_origin("https://u:p@h").is_err() && canonical_origin("nope").is_err());
    }

    #[test]
    fn saved_token_only_goes_to_bound_kind_and_origin() {
        let mut config = Config::default();
        config.host.url = "https://gitlab.example.com".into();
        config.tracker.url = "https://youtrack.example.com".into();
        assert!(saved_host_token_allowed(&config).is_err(), "bağ yoksa kasadaki belirteç kullanılmaz");
        assert!(bind_tokens_if_missing(&mut config), "göç: mevcut ayarla bağlanır");
        assert!(saved_host_token_allowed(&config).is_ok() && saved_tracker_token_allowed(&config).is_ok());
        assert!(!bind_tokens_if_missing(&mut config), "ikinci okumada değişmez");
        // Arayüzden başka host ya da tür gelirse kasadaki belirteç gitmez.
        let mut moved = config.clone();
        moved.host.url = "https://evil.example.com".into();
        assert_eq!(saved_host_token_allowed(&moved).unwrap_err(), TOKEN_REBIND_ERROR);
        let mut port = config.clone();
        port.host.url = format!("{}:8443", config.host.url);
        assert!(saved_host_token_allowed(&port).is_err(), "kapı da kökenin parçası");
        let mut kind = config.clone();
        kind.host.kind = HostKind::GitHub;
        assert!(saved_host_token_allowed(&kind).is_err(), "tür değişti");
        let mut tracker = config.clone();
        tracker.tracker.kind = TrackerKind::JiraDc;
        assert!(saved_tracker_token_allowed(&tracker).is_err());
        let mut path = config.clone();
        path.host.url = format!("{}/", config.host.url);
        assert!(saved_host_token_allowed(&path).is_ok(), "yol kökeni değiştirmez");
    }

    #[test]
    fn save_keeps_binding_only_for_same_target_or_new_token() {
        let old = token_binding(&HostKind::GitLab, "https://gitlab.example.com").unwrap();
        assert_eq!(next_binding(&old, &HostKind::GitLab, "https://gitlab.example.com/", false).unwrap(), old);
        assert_eq!(next_binding(&old, &HostKind::GitLab, "https://other.example.com", false).unwrap_err(), TOKEN_REBIND_ERROR);
        assert_eq!(next_binding(&old, &HostKind::GitHub, "https://gitlab.example.com", false).unwrap_err(), TOKEN_REBIND_ERROR);
        assert_eq!(next_binding(&old, &HostKind::GitLab, "https://other.example.com", true).unwrap(), "gitlab https://other.example.com:443");
        assert!(next_binding("", &HostKind::GitLab, "https://gitlab.example.com", false).is_err(), "bağsız eski belirteç kullanılmaz");
    }

    /// Tek istek kabul eden ham HTTP sunucusu: gelen isteği (başlıklarla) kanala yazar, verilen yanıtı döner.
    async fn one_shot(response: String) -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (port, rx)
    }

    #[tokio::test]
    async fn private_token_does_not_follow_redirect_to_other_port() {
        let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]".to_string();
        let (other_port, mut other_rx) = one_shot(ok).await;
        let redirect = format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{other_port}/api/v4/projects/x/merge_requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let (port, mut rx) = one_shot(redirect).await;
        let client = reqwest::Client::builder().no_proxy().redirect(redirect_policy()).build().unwrap();
        let mut config = Config::default();
        config.host.url = format!("http://127.0.0.1:{port}");
        config.host.repo = "x".into();
        let host = build_host_with(&client, &config, "gizli-belirtec".into()).unwrap();
        let result = host.find_open_change("dal").await;
        assert!(result.is_err(), "302 izlenmez, çağırana hata olarak döner");
        let first = rx.recv().await.unwrap();
        assert!(first.to_ascii_lowercase().contains("private-token: gizli-belirtec"));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(other_rx.try_recv().is_err(), "başka kapıdaki sunucuya hiç istek gitmedi");
        // Varsayılan politika aynı durumda belirteci taşırdı (düzeltmenin gerekçesi).
        let (port2, _rx2) = one_shot(format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{other_port}/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
        let naive = reqwest::Client::builder().no_proxy().build().unwrap();
        let _ = naive.get(format!("http://127.0.0.1:{port2}/")).header("PRIVATE-TOKEN", "gizli-belirtec").send().await;
        let leaked = other_rx.recv().await.unwrap();
        assert!(leaked.to_ascii_lowercase().contains("private-token: gizli-belirtec"));
    }

    #[tokio::test]
    async fn same_origin_redirects_are_still_followed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for i in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let reply = if i == 0 { format!("HTTP/1.1 301 Moved\r\nLocation: http://127.0.0.1:{port}/b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n") }
                    else { "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string() };
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let client = reqwest::Client::builder().no_proxy().redirect(redirect_policy()).build().unwrap();
        let response = client.get(format!("http://127.0.0.1:{port}/a")).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "ok");
    }
}
