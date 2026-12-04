//! Sağlayıcı kaydı ve kullanım sınırında sıradaki sağlayıcıya geçen ortak yürütücü.
use super::{process, AgentCapabilities, AgentOutcome, AgentRun, ErrorKind, SessionMode, ToolProfile};
use crate::{model::{ClaudeUsage, Config}, rules};
use chrono::{DateTime, Utc};
use std::{collections::HashMap, future::Future, path::Path, pin::Pin,
    sync::{atomic::{AtomicBool, Ordering}, Mutex}};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BackendId(&'static str);

impl BackendId {
    pub const fn new(id: &'static str) -> Self { Self(id) }
    pub const fn as_str(self) -> &'static str { self.0 }
    // Mevcut çağıranların Backend::Claude / Backend::Codex adları için uyumluluk.
    #[allow(non_upper_case_globals)]
    pub const Claude: Self = Self::new("claude");
    #[allow(non_upper_case_globals)]
    pub const Codex: Self = Self::new("codex");
}

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type Log<'a> = &'a mut (dyn FnMut(String) + Send);
pub type OnSession<'a> = &'a mut (dyn FnMut(&str) + Send);

pub struct RunContext<'a> {
    pub config: &'a Config,
    pub worktree: &'a Path,
    pub run: &'a mut AgentRun,
    pub cancel: &'a AtomicBool,
    pub log: Log<'a>,
    pub on_session: OnSession<'a>,
}

/// Yeni bir CLI, bu sözleşmeyi uygulayıp kayda eklenir; yürütücü değişmez.
pub trait AgentBackend: Send + Sync {
    fn id(&self) -> BackendId;
    fn name(&self) -> &'static str;
    /// Kalıcı oturum kimliğinin öneki; eski Claude kimlikleri için boş metin.
    fn session_prefix(&self) -> &'static str;
    /// Varsayılan Claude/Codex düzeyidir; eksik yeteneği olan CLI bunu ezer.
    fn capabilities(&self) -> AgentCapabilities { AgentCapabilities::default() }
    fn run<'a>(&'a self, context: RunContext<'a>) -> BackendFuture<'a, Result<AgentOutcome, String>>;
    fn classify_error(&self, error: &str) -> ErrorKind {
        if rules::is_usage_limit_error(error) { ErrorKind::UsageLimit } else { ErrorKind::Other }
    }
    fn usage<'a>(&'a self, _client: &'a reqwest::Client, _config: &'a Config) -> BackendFuture<'a, Result<ClaudeUsage, String>> {
        Box::pin(async { Err("Ajan kullanım bilgisi henüz yok".into()) })
    }
}

#[derive(Default)]
pub struct AgentRegistry { backends: HashMap<BackendId, Box<dyn AgentBackend>> }

impl AgentRegistry {
    pub fn register(&mut self, backend: impl AgentBackend + 'static) -> Result<(), String> {
        let id = backend.id();
        if id.as_str().is_empty() || !id.as_str().bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') {
            return Err(format!("Geçersiz ajan backend kimliği: {}", id.as_str()));
        }
        if self.backends.contains_key(&id) { return Err(format!("Ajan backend'i zaten kayıtlı: {}", id.as_str())); }
        let prefix = backend.session_prefix();
        if self.backends.values().any(|b| b.session_prefix() == prefix || (!prefix.is_empty() && !b.session_prefix().is_empty()
            && (prefix.starts_with(b.session_prefix()) || b.session_prefix().starts_with(prefix)))) {
            return Err(format!("Ajan oturum öneki zaten kayıtlı: {}", prefix));
        }
        self.backends.insert(id, Box::new(backend));
        Ok(())
    }

    pub fn get(&self, id: BackendId) -> Result<&dyn AgentBackend, String> {
        self.backends.get(&id).map(Box::as_ref).ok_or_else(|| format!("Bilinmeyen ajan backend'i: {}", id.as_str()))
    }

    pub fn resolve(&self, name: &str) -> Result<BackendId, String> {
        self.backends.keys().find(|id| id.as_str() == name).copied().ok_or_else(|| format!("Bilinmeyen ajan backend'i: {}", name))
    }

    fn session_owner(&self, session: &str) -> Option<BackendId> {
        self.backends.values().filter(|b| session.starts_with(b.session_prefix()))
            .max_by_key(|b| b.session_prefix().len()).map(|b| b.id())
    }

    pub(super) fn prepare_session(&self, run: &mut AgentRun, selected: BackendId) {
        if let SessionMode::Resume(id) = &run.session {
            if self.session_owner(id) != Some(selected) {
                run.session = SessionMode::New(uuid::Uuid::new_v4().to_string());
                run.prompt.push_str("\nBackend değişti; önceki oturumun bağlamı yok. Mevcut git status/diff ve görevdeki kuralları okuyarak devam et.");
            }
        }
    }
}

/// Sıralı ve döngüsüz yedek zinciri. Sağlayıcıların hepsi koşudan önce kayıtta doğrulanır.
pub struct FallbackChain { ids: Vec<BackendId> }
impl FallbackChain {
    pub fn new(ids: Vec<BackendId>) -> Result<Self, String> {
        if ids.is_empty() { return Err("Ajan yedek zinciri boş olamaz".into()); }
        for (index, id) in ids.iter().enumerate() {
            if ids[..index].contains(id) { return Err(format!("Ajan yedek zincirinde tekrar: {}", id.as_str())); }
        }
        Ok(Self { ids })
    }

    pub(super) fn start_index(&self, limits: &dyn LimitStore, now: DateTime<Utc>) -> usize {
        self.ids.iter().position(|id| !limit_active(limits.get(*id).as_deref(), now)).unwrap_or(self.ids.len() - 1)
    }

    pub fn ids(&self) -> &[BackendId] { &self.ids }

    /// Turun araç profiline uygun zincir. Salt okunur turda (inceleme, öneri, doğrulama) güvenilir salt okunur kipi
    /// olmayan ajanlar atlanır; zincirde böyle bir ajan kalmazsa tur hiç başlamaz. Kodlama turunda zincir aynen kalır.
    pub fn for_tools(&self, registry: &AgentRegistry, tools: ToolProfile) -> Result<(FallbackChain, Vec<BackendId>), String> {
        if tools != ToolProfile::ReadOnly { return Ok((FallbackChain { ids: self.ids.clone() }, Vec::new())); }
        let mut kept = Vec::new();
        let mut skipped = Vec::new();
        for id in &self.ids {
            if registry.get(*id)?.capabilities().read_only_mode { kept.push(*id); } else { skipped.push(*id); }
        }
        if kept.is_empty() {
            let names: Vec<&str> = skipped.iter().filter_map(|id| registry.get(*id).ok().map(|b| b.name())).collect();
            return Err(format!("Salt okunur tur için uygun ajan yok: {} salt okunur kipi desteklemiyor. Yedek ajanlara Claude ya da Codex ekleyin.", names.join(", ")));
        }
        Ok((FallbackChain { ids: kept }, skipped))
    }
}

pub fn limit_active(until: Option<&str>, now: DateTime<Utc>) -> bool {
    until.is_some() && !rules::usage_limit_due(until, now)
}

/// Kalıcılaştırma biçimi yürütücüden ayrı tutulur. Üretimde eski Codex alanına bir bağdaştırıcı kullanılır.
pub trait LimitStore: Sync {
    fn get(&self, backend: BackendId) -> Option<String>;
    fn set(&self, backend: BackendId, until: String);
}
impl LimitStore for Mutex<HashMap<BackendId, String>> {
    fn get(&self, backend: BackendId) -> Option<String> { self.lock().unwrap_or_else(|e| e.into_inner()).get(&backend).cloned() }
    fn set(&self, backend: BackendId, until: String) { self.lock().unwrap_or_else(|e| e.into_inner()).insert(backend, until); }
}

pub(super) fn tag_limit(error: String, produced_by: BackendId) -> String {
    if error.contains("[ajan:") { error } else { format!("[ajan:{}] {}", produced_by.as_str(), error) }
}

fn limit_time(rfc3339: &str) -> String {
    DateTime::parse_from_rfc3339(rfc3339).map(|t| t.with_timezone(&chrono::Local).format("%d.%m %H:%M").to_string()).unwrap_or_else(|_| rfc3339.into())
}

/// Yalnız kullanım sınırında yedeğe geçer; iptal ve diğer hatalar zinciri hemen durdurur.
pub async fn run_with_registry(registry: &AgentRegistry, chain: &FallbackChain, context: RunContext<'_>, limits: &dyn LimitStore) -> Result<AgentOutcome, String> {
    for id in chain.ids() { registry.get(*id)?; }
    let RunContext { config, worktree, run, cancel, log, on_session } = context;
    if cancel.load(Ordering::SeqCst) { return Err("Ajan durduruldu.".into()); }
    let (filtered, skipped) = chain.for_tools(registry, run.tools)?;
    if skipped.first() == chain.ids.first() {
        log(format!("{} salt okunur kipi desteklemiyor; bu tur {} ile koşuyor.", registry.get(chain.ids[0])?.name(), registry.get(filtered.ids[0])?.name()));
    }
    let chain = &filtered;
    let start = chain.start_index(limits, Utc::now());
    if start > 0 {
        let selected = registry.get(chain.ids[0])?;
        let routed = registry.get(chain.ids[start])?;
        log(format!("{} kullanım sınırı sürüyor (kalkış {}), aşama {} ile koşuyor.", selected.name(), limits.get(selected.id()).as_deref().map(limit_time).unwrap_or_default(), routed.name()));
    }
    let mut index = start;
    loop {
        if index > start && cancel.load(Ordering::SeqCst) { return Err("Ajan durduruldu.".into()); }
        let backend = registry.get(chain.ids[index])?;
        registry.prepare_session(run, backend.id());
        let result = backend.run(RunContext { config, worktree, run, cancel, log, on_session }).await;
        match result {
            Err(error) if backend.classify_error(&error) == ErrorKind::UsageLimit => {
                if cancel.load(Ordering::SeqCst) || index + 1 == chain.ids.len() { return Err(tag_limit(error, backend.id())); }
                let next_index = (index + 1..chain.ids.len()).find(|&candidate| !limit_active(limits.get(chain.ids[candidate]).as_deref(), Utc::now()))
                    .unwrap_or(chain.ids.len() - 1);
                let next = registry.get(chain.ids[next_index])?;
                let until = rules::usage_limit_retry_at(&error, chrono::Local::now().fixed_offset()).to_rfc3339();
                log(format!("{} kullanım sınırı doldu (kalkış {}), aşama {} ile sürüyor.", backend.name(), limit_time(&until), next.name()));
                limits.set(backend.id(), until);
                if run.tools == ToolProfile::Coding && process::has_uncommitted_changes(worktree).await {
                    log(format!("Uyarı: {} koşusundan kalan kaydedilmemiş değişiklikler var; {} bunların üzerinden sürüyor.", backend.name(), next.name()));
                }
                index = next_index;
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::time::Duration;

    const ONE: BackendId = BackendId::new("one");
    const TWO: BackendId = BackendId::new("two");
    const THREE: BackendId = BackendId::new("three");

    #[derive(Debug, PartialEq)]
    struct Call { id: BackendId, resumed: bool, changed: bool }

    struct FakeBackend {
        id: BackendId,
        prefix: &'static str,
        error: Option<&'static str>,
        cancel_after: bool,
        read_only: bool,
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl AgentBackend for FakeBackend {
        fn id(&self) -> BackendId { self.id }
        fn name(&self) -> &'static str { self.id.as_str() }
        fn session_prefix(&self) -> &'static str { self.prefix }
        fn capabilities(&self) -> AgentCapabilities { AgentCapabilities { read_only_mode: self.read_only, ..Default::default() } }
        fn classify_error(&self, error: &str) -> ErrorKind {
            // Sağlayıcıya özgü sınır metni ortak kuralların listesinde bulunmak zorunda değil.
            if error == "fake quota" { ErrorKind::UsageLimit } else { ErrorKind::Other }
        }
        fn run<'a>(&'a self, context: RunContext<'a>) -> BackendFuture<'a, Result<AgentOutcome, String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(Call { id: self.id, resumed: matches!(context.run.session, SessionMode::Resume(_)), changed: context.run.prompt.contains("Backend değişti") });
                let session = format!("{}thread", self.prefix);
                context.run.session = SessionMode::Resume(session.clone());
                (context.on_session)(&session);
                (context.log)(format!("{} koştu", self.name()));
                if self.cancel_after { context.cancel.store(true, Ordering::SeqCst); }
                match self.error {
                    Some(error) => Err(error.into()),
                    None => Ok(AgentOutcome { text: self.id.as_str().into(), session_id: Some(session), ..Default::default() }),
                }
            })
        }
        fn usage<'a>(&'a self, _client: &'a reqwest::Client, _config: &'a Config) -> BackendFuture<'a, Result<ClaudeUsage, String>> {
            Box::pin(async { Ok(ClaudeUsage { error: Some("fake usage".into()), ..Default::default() }) })
        }
    }

    fn fake(id: BackendId, prefix: &'static str, error: Option<&'static str>, calls: &Arc<Mutex<Vec<Call>>>) -> FakeBackend {
        FakeBackend { id, prefix, error, cancel_after: false, read_only: true, calls: calls.clone() }
    }

    #[derive(Default)]
    struct FakeLimits(Mutex<HashMap<BackendId, String>>);
    impl LimitStore for FakeLimits {
        fn get(&self, id: BackendId) -> Option<String> { self.0.lock().unwrap().get(&id).cloned() }
        fn set(&self, id: BackendId, until: String) { self.0.lock().unwrap().insert(id, until); }
    }

    fn run() -> AgentRun {
        AgentRun { label: "test".into(), issue_id: String::new(), prompt: "rules".into(), session: SessionMode::Resume("one:old".into()), max_turns: 1,
            timeout: Duration::from_secs(1), tools: ToolProfile::ReadOnly, schema: None }
    }

    async fn execute(registry: &AgentRegistry, ids: Vec<BackendId>, limits: &FakeLimits, cancel: &AtomicBool) -> Result<AgentOutcome, String> {
        run_with_registry(registry, &FallbackChain::new(ids).unwrap(), RunContext { config: &Config::default(), worktree: Path::new("."),
            run: &mut run(), cancel, log: &mut |_| {}, on_session: &mut |_| {} }, limits).await
    }

    #[test]
    fn registry_resolves_new_provider_and_rejects_duplicate_or_invalid_registration() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", None, &calls)).unwrap();
        assert_eq!(registry.resolve("one").unwrap(), ONE);
        assert_eq!(registry.get(ONE).unwrap().name(), "one");
        assert!(registry.resolve("missing").is_err());
        assert!(registry.get(TWO).is_err());
        assert!(registry.register(fake(ONE, "different:", None, &calls)).is_err());
        assert!(registry.register(fake(TWO, "one:", None, &calls)).is_err());
        assert!(registry.register(fake(TWO, "one:nested:", None, &calls)).is_err());
        assert!(registry.register(fake(BackendId::new(""), "empty:", None, &calls)).is_err());
        assert!(registry.register(fake(BackendId::new("bad] tag"), "bad:", None, &calls)).is_err());
        registry.register(fake(TWO, "two:", None, &calls)).unwrap();
        assert_eq!(registry.resolve("two").unwrap(), TWO);
    }

    #[test]
    fn fallback_chain_rejects_empty_or_cyclic_order() {
        assert!(FallbackChain::new(vec![]).is_err());
        assert!(FallbackChain::new(vec![ONE, TWO, ONE]).is_err());
        assert!(FallbackChain::new(vec![ONE, TWO, THREE]).is_ok());
    }

    #[tokio::test]
    async fn missing_fallback_is_rejected_before_any_provider_runs() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", None, &calls)).unwrap();
        assert!(execute(&registry, vec![ONE, TWO], &FakeLimits::default(), &AtomicBool::new(false)).await.unwrap_err().contains("two"));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn fake_chain_falls_back_twice_records_limits_and_isolates_sessions() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", Some("fake quota"), &calls)).unwrap();
        registry.register(fake(TWO, "two:", Some("fake quota"), &calls)).unwrap();
        registry.register(fake(THREE, "three:", None, &calls)).unwrap();
        let limits = FakeLimits::default();
        let mut logs = Vec::new();
        let mut sessions = Vec::new();
        let mut run = run();
        let outcome = run_with_registry(&registry, &FallbackChain::new(vec![ONE, TWO, THREE]).unwrap(), RunContext {
            config: &Config::default(), worktree: Path::new("."), run: &mut run, cancel: &AtomicBool::new(false),
            log: &mut |line| logs.push(line), on_session: &mut |id| sessions.push(id.to_string()) }, &limits).await.unwrap();
        assert_eq!(outcome.text, "three");
        assert_eq!(*calls.lock().unwrap(), vec![Call { id: ONE, resumed: true, changed: false }, Call { id: TWO, resumed: false, changed: true }, Call { id: THREE, resumed: false, changed: true }]);
        assert_eq!(sessions, ["one:thread", "two:thread", "three:thread"]);
        assert!(logs.iter().any(|line| line.ends_with("aşama two ile sürüyor.")));
        assert!(logs.iter().any(|line| line.ends_with("aşama three ile sürüyor.")));
        assert!(limit_active(limits.get(ONE).as_deref(), Utc::now()));
        assert!(limit_active(limits.get(TWO).as_deref(), Utc::now()));
        assert!(limits.get(THREE).is_none());
    }

    #[tokio::test]
    async fn ordinary_error_and_cancellation_do_not_fall_back_or_record_limits() {
        for (error, cancelled) in [("connection reset", false), ("fake quota", true)] {
            let calls = Arc::default();
            let mut registry = AgentRegistry::default();
            let mut first = fake(ONE, "one:", Some(error), &calls);
            first.cancel_after = cancelled;
            registry.register(first).unwrap();
            registry.register(fake(TWO, "two:", None, &calls)).unwrap();
            let limits = FakeLimits::default();
            let result = execute(&registry, vec![ONE, TWO], &limits, &AtomicBool::new(false)).await.unwrap_err();
            assert_eq!(result, if cancelled { "[ajan:one] fake quota" } else { error });
            assert_eq!(calls.lock().unwrap().len(), 1);
            assert!(limits.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn already_cancelled_run_never_calls_a_provider() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", None, &calls)).unwrap();
        assert_eq!(execute(&registry, vec![ONE], &FakeLimits::default(), &AtomicBool::new(true)).await.unwrap_err(), "Ajan durduruldu.");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn active_limits_skip_providers_and_expired_or_invalid_limits_retry_them() {
        for (until, expected) in [("2999-01-01T00:00:00Z", TWO), ("2000-01-01T00:00:00Z", ONE), ("bozuk", ONE)] {
            let calls = Arc::default();
            let mut registry = AgentRegistry::default();
            registry.register(fake(ONE, "one:", None, &calls)).unwrap();
            registry.register(fake(TWO, "two:", None, &calls)).unwrap();
            let limits = FakeLimits::default();
            limits.set(ONE, until.into());
            assert_eq!(execute(&registry, vec![ONE, TWO], &limits, &AtomicBool::new(false)).await.unwrap().text, expected.as_str());
            assert_eq!(calls.lock().unwrap()[0].id, expected);
        }
    }

    #[tokio::test]
    async fn new_limit_skips_already_limited_middle_provider() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", Some("fake quota"), &calls)).unwrap();
        registry.register(fake(TWO, "two:", None, &calls)).unwrap();
        registry.register(fake(THREE, "three:", None, &calls)).unwrap();
        let limits = FakeLimits::default();
        limits.set(TWO, "2999-01-01T00:00:00Z".into());
        assert_eq!(execute(&registry, vec![ONE, TWO, THREE], &limits, &AtomicBool::new(false)).await.unwrap().text, "three");
        assert_eq!(calls.lock().unwrap().iter().map(|c| c.id).collect::<Vec<_>>(), [ONE, THREE]);
    }

    #[tokio::test]
    async fn exhausted_chain_tags_last_owner_and_preserves_single_backend_limit_behavior() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", Some("fake quota"), &calls)).unwrap();
        registry.register(fake(TWO, "two:", Some("fake quota"), &calls)).unwrap();
        let limits = FakeLimits::default();
        assert_eq!(execute(&registry, vec![ONE], &limits, &AtomicBool::new(false)).await.unwrap_err(), "[ajan:one] fake quota");
        assert!(limits.get(ONE).is_none(), "tek sağlayıcıda mevcut bekleme yolu sınırı kalıcılaştırır");
        let error = execute(&registry, vec![ONE, TWO], &limits, &AtomicBool::new(false)).await.unwrap_err();
        assert_eq!(error, "[ajan:two] fake quota");
        assert_eq!(super::super::strip_limit_tag(&error), "fake quota");
        assert!(limits.get(ONE).is_some());
        assert!(limits.get(TWO).is_none());
    }

    #[tokio::test]
    async fn all_known_limits_still_try_last_provider_as_legacy_routing_did() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", None, &calls)).unwrap();
        registry.register(fake(TWO, "two:", None, &calls)).unwrap();
        let limits = FakeLimits::default();
        for id in [ONE, TWO] { limits.set(id, "2999-01-01T00:00:00Z".into()); }
        assert_eq!(execute(&registry, vec![ONE, TWO], &limits, &AtomicBool::new(false)).await.unwrap().text, "two");
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn registry_dispatches_usage_to_fake_provider() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", None, &calls)).unwrap();
        let usage = registry.get(registry.resolve("one").unwrap()).unwrap().usage(&reqwest::Client::new(), &Config::default()).await.unwrap();
        assert_eq!(usage.error.as_deref(), Some("fake usage"));
        assert!(calls.lock().unwrap().is_empty());
    }

    async fn execute_with(registry: &AgentRegistry, ids: Vec<BackendId>, tools: ToolProfile, logs: &mut Vec<String>) -> Result<AgentOutcome, String> {
        let mut run = AgentRun { tools, ..run() };
        run_with_registry(registry, &FallbackChain::new(ids).unwrap(), RunContext { config: &Config::default(), worktree: Path::new("."),
            run: &mut run, cancel: &AtomicBool::new(false), log: &mut |line| logs.push(line), on_session: &mut |_| {} }, &FakeLimits::default()).await
    }

    #[tokio::test]
    async fn read_only_turn_skips_backend_without_read_only_mode_but_coding_turn_keeps_it() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(FakeBackend { read_only: false, ..fake(ONE, "one:", None, &calls) }).unwrap();
        registry.register(fake(TWO, "two:", None, &calls)).unwrap();
        let mut logs = Vec::new();
        assert_eq!(execute_with(&registry, vec![ONE, TWO], ToolProfile::ReadOnly, &mut logs).await.unwrap().text, "two");
        assert!(logs.iter().any(|l| l == "one salt okunur kipi desteklemiyor; bu tur two ile koşuyor."), "{:?}", logs);
        assert_eq!(execute_with(&registry, vec![ONE, TWO], ToolProfile::Coding, &mut Vec::new()).await.unwrap().text, "one");
        assert_eq!(calls.lock().unwrap().iter().map(|c| c.id).collect::<Vec<_>>(), [TWO, ONE]);
    }

    #[tokio::test]
    async fn read_only_turn_without_any_capable_backend_never_starts() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(FakeBackend { read_only: false, ..fake(ONE, "one:", None, &calls) }).unwrap();
        let error = execute_with(&registry, vec![ONE], ToolProfile::ReadOnly, &mut Vec::new()).await.unwrap_err();
        assert!(error.starts_with("Salt okunur tur için uygun ajan yok: one"), "{}", error);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn read_only_fallback_after_limit_also_skips_incapable_middle_backend() {
        let calls = Arc::default();
        let mut registry = AgentRegistry::default();
        registry.register(fake(ONE, "one:", Some("fake quota"), &calls)).unwrap();
        registry.register(FakeBackend { read_only: false, ..fake(TWO, "two:", None, &calls) }).unwrap();
        registry.register(fake(THREE, "three:", None, &calls)).unwrap();
        let mut logs = Vec::new();
        assert_eq!(execute_with(&registry, vec![ONE, TWO, THREE], ToolProfile::ReadOnly, &mut logs).await.unwrap().text, "three");
        assert_eq!(calls.lock().unwrap().iter().map(|c| c.id).collect::<Vec<_>>(), [ONE, THREE]);
        assert!(!logs.iter().any(|l| l.contains("salt okunur kipi desteklemiyor")), "seçili ajan destekliyorsa yönlendirme satırı yazılmaz");
    }

    #[test]
    fn builtin_capabilities_route_reviews_away_from_gemini_and_opencode() {
        let registry = crate::agent::builtin_registry();
        for (name, read_only) in [("claude", true), ("codex", true), ("gemini", false), ("opencode", false)] {
            assert_eq!(registry.get(registry.resolve(name).unwrap()).unwrap().capabilities().read_only_mode, read_only, "{}", name);
        }
        let config = { let mut c = Config::default(); c.agent.backend = "gemini".into(); c.agent.fallback = vec!["opencode".into(), "codex".into()]; c };
        let chain = crate::agent::configured_chain(&registry, &config).unwrap();
        let (review, skipped) = chain.for_tools(&registry, ToolProfile::ReadOnly).unwrap();
        assert_eq!(review.ids().iter().map(|id| id.as_str()).collect::<Vec<_>>(), ["codex"]);
        assert_eq!(skipped.len(), 2);
        let (coding, _) = chain.for_tools(&registry, ToolProfile::Coding).unwrap();
        assert_eq!(coding.ids().len(), 3);
    }
}
