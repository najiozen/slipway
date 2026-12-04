//! İlk açılış kurulum sihirbazının komutları: depo incelemesi (origin adresinden sağlayıcı önerisi, commit kimliği,
//! taban dal, proje profili), kurulu ajan CLI'leri, kaydetmeden bağlantı denemesi ve arayüz dili.
use crate::{
    model::{check_rows, CheckResult, CheckRow, Config, HostKind},
    profile, providers, Core,
};
use providers::CodeHost;
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tauri::State;

/// origin adresinden çıkarılan kod barındırma önerisi; tür tanınmazsa `kind` boştur.
#[derive(Serialize, Debug, Default, PartialEq, Eq)]
pub struct RemoteSuggestion {
    pub kind: Option<HostKind>,
    pub url: String,
    pub repo: String,
}

#[derive(Serialize, Debug, Default, PartialEq, Eq)]
pub struct ProfileInfo {
    pub exists: bool,
    pub path: String,
    pub name: String,
    pub error: Option<String>,
    /// Dosyanın ilk kısmı (en çok 4000 karakter).
    pub preview: String,
}

#[derive(Serialize, Debug, Default)]
pub struct RepoInfo {
    pub exists: bool,
    pub is_repo: bool,
    /// Kimlik bilgisi ayıklanmış origin adresi.
    pub remote: String,
    pub suggestion: Option<RemoteSuggestion>,
    pub author_name: String,
    pub author_email: String,
    pub base_branch: String,
    pub worktree_root: String,
    pub profile: ProfileInfo,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct AgentCli {
    pub id: &'static str,
    pub name: &'static str,
    pub found: bool,
    pub path: String,
}

/// `https://`, `ssh://` ve `git@host:yol` biçimlerini okur. Kullanıcı adı/belirteç önerilen adrese taşınmaz.
pub fn parse_remote(remote: &str) -> Option<RemoteSuggestion> {
    let remote = remote.trim();
    let (host, path) = if let Some(rest) = remote.strip_prefix("https://").or_else(|| remote.strip_prefix("http://")) {
        let (authority, path) = rest.split_once('/')?;
        (authority.rsplit('@').next()?.to_string(), path)
    } else if let Some(rest) = remote.strip_prefix("ssh://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        // SSH bağlantı noktası web adresine ait değildir.
        (host.split(':').next()?.to_string(), path)
    } else if let Some((user_host, path)) = remote.split_once(':') {
        // scp biçimi; `C:\yol` gibi yerel yollar ve `dosya://` gibi şemalar elenir.
        if user_host.contains('/') || user_host.contains('\\') || path.starts_with("//") { return None; }
        let host = user_host.rsplit('@').next()?;
        if host.len() < 2 { return None; }
        (host.to_string(), path)
    } else {
        return None;
    };
    let repo = path.trim_matches('/').trim_end_matches(".git").trim_matches('/').to_string();
    if host.is_empty() || repo.split('/').filter(|part| !part.is_empty()).count() < 2 { return None; }
    let lower = host.to_ascii_lowercase();
    let kind = if lower.contains("github") { Some(HostKind::GitHub) } else if lower.contains("gitlab") { Some(HostKind::GitLab) } else { None };
    // `github.com-is` gibi SSH takma adları github.com'a gider.
    let url = if lower.starts_with("github.com") { "https://github.com".to_string() } else { format!("https://{}", host) };
    Some(RemoteSuggestion { kind, url, repo })
}

/// Gösterim için: `https://kullanici:belirtec@sunucu/...` adresinden kimlik bilgisi çıkarılır.
pub fn redact_remote(remote: &str) -> String {
    let remote = remote.trim();
    for scheme in ["https://", "http://"] {
        if let Some(rest) = remote.strip_prefix(scheme) {
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = authority.rsplit('@').next().unwrap_or(authority);
            return if path.is_empty() { format!("{scheme}{host}") } else { format!("{scheme}{host}/{path}") };
        }
    }
    remote.to_string()
}

/// `git symbolic-ref --short refs/remotes/origin/HEAD` çıktısından dal adı (`origin/main` → `main`).
pub fn base_from_origin_head(output: &str) -> String {
    let value = output.trim();
    value.strip_prefix("origin/").unwrap_or(value).to_string()
}

/// Worktree klasörü depo içinde olamaz: deponun yanında `<ad>-worktrees` önerilir.
pub fn default_worktree_root(repo: &Path) -> String {
    match (repo.parent(), repo.file_name()) {
        (Some(parent), Some(name)) => parent.join(format!("{}-worktrees", name.to_string_lossy())).to_string_lossy().to_string(),
        _ => String::new(),
    }
}

/// Depodaki `.slipway/profile.toml`: varsa adı ve önizlemesi, okunamıyorsa hatası.
pub fn profile_info(repo: &Path) -> ProfileInfo {
    let Some(path) = profile::ProjectProfile::repo_file(repo) else {
        return ProfileInfo { path: repo.join(profile::REPO_PROFILE).to_string_lossy().to_string(), ..Default::default() };
    };
    let text = fs::read_to_string(&path).unwrap_or_default();
    let preview: String = text.chars().take(4000).collect();
    let (name, error) = match profile::ProjectProfile::load(repo, None) {
        Ok(loaded) => (loaded.name, None),
        Err(error) => (String::new(), Some(error)),
    };
    ProfileInfo { exists: true, path: path.to_string_lossy().to_string(), name, error, preview }
}

async fn git_line(repo: &Path, args: &[&str]) -> String {
    crate::git(repo, args).await.map(|out| out.trim().to_string()).unwrap_or_default()
}

#[tauri::command]
pub async fn inspect_repo(repo_path: String) -> RepoInfo {
    let repo = PathBuf::from(repo_path.trim());
    if repo.as_os_str().is_empty() || !repo.is_dir() { return RepoInfo::default(); }
    let mut info = RepoInfo { exists: true, worktree_root: default_worktree_root(&repo), profile: profile_info(&repo), ..Default::default() };
    info.is_repo = crate::git(&repo, &["rev-parse", "--git-dir"]).await.is_ok();
    if !info.is_repo { return info; }
    let remote = git_line(&repo, &["remote", "get-url", "origin"]).await;
    info.suggestion = parse_remote(&remote);
    info.remote = redact_remote(&remote);
    info.author_name = git_line(&repo, &["config", "user.name"]).await;
    info.author_email = git_line(&repo, &["config", "user.email"]).await;
    info.base_branch = base_from_origin_head(&git_line(&repo, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).await);
    info
}

/// Kurulu ajan CLI'leri: ayardaki komut ya da varsayılan ad PATH'te (işin PATH'i dahil) aranır; Claude ve Codex için
/// bilinen kurulum yerlerine de bakılır.
#[tauri::command]
pub fn detect_agents(core: State<'_, Arc<Core>>) -> Vec<AgentCli> {
    let config = core.config.lock().unwrap().clone();
    agents_on(&config)
}

fn agents_on(config: &Config) -> Vec<AgentCli> {
    let b = &config.agent.backends;
    [("claude", "Claude Code", &b.claude.path), ("codex", "Codex", &b.codex.path), ("gemini", "Gemini CLI", &b.gemini.path), ("opencode", "opencode", &b.opencode.path)]
        .into_iter()
        .map(|(id, name, configured)| {
            let found = crate::agent::cli::find_executable(configured, id, config).or_else(|| match id {
                "claude" => Some(crate::claude::claude_executable(configured)).filter(|p| p.is_file()),
                "codex" => Some(crate::codex::codex_executable(configured)).filter(|p| p.is_file()),
                _ => None,
            });
            AgentCli { id, name, found: found.is_some(), path: found.map(|p| p.to_string_lossy().to_string()).unwrap_or_default() }
        })
        .collect()
}

/// Yazılan belirteç öncelikli; boşsa kasadaki kullanılır.
/// Yazılan belirteç her zaman kullanılır. Kasadaki belirteç yalnız bağlı olduğu (tür, köken) hedefe gider: `bound`
/// false ise (arayüzden gelen adres ya da tür kayıtlı bağdan farklı) kasaya hiç bakılmaz, anlaşılır hata döner.
fn pick_token(typed: Option<String>, bound: bool, saved: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    match typed.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
        Some(token) => Ok(token),
        None if !bound => Err(providers::TOKEN_REBIND_ERROR.to_string()),
        None => saved().ok().filter(|t| !t.trim().is_empty()).ok_or_else(|| "Token yok".to_string()),
    }
}

/// Kod barındırma denetim satırları (Ayarlar'daki bağlantı denetimi ve sihirbaz aynı satırları kullanır).
pub async fn host_checks(host: &dyn CodeHost, config: &Config) -> Vec<CheckResult> {
    let (host_label, change_abbr) = (config.host.kind.label(), config.host.kind.change_abbr());
    let mut checks = vec![match host.find_open_change("__slipway_probe__").await {
        Ok(_) => CheckResult { name: format!("{} {} okuma", host_label, change_abbr), ok: true, detail: format!("{} listesi okunuyor · oluşturma yetkisi ilk kullanımda sınanır", change_abbr) },
        Err(error) => CheckResult { name: format!("{} {} okuma", host_label, change_abbr), ok: false, detail: error.to_string() },
    }];
    let mut names = Vec::new();
    let mut ok = true;
    for id in config.host.reviewers.iter().chain(config.host.assignees.iter()) {
        match host.user_name(id).await {
            Ok(name) => names.push(format!("{}={}", id, name)),
            Err(error) => { ok = false; names.push(format!("{}: {}", id, error)); }
        }
    }
    checks.push(CheckResult { name: format!("{} kullanıcılar", host_label), ok, detail: names.join(", ") });
    if let Some(note) = host.merge_settings_note(config.host.squash, config.host.delete_source_branch).await { checks.push(note); }
    checks
}

/// Kaydetmeden bağlantı denemesi: `target` "tracker" ya da "host". Belirteç boşsa kasadaki kullanılır.
#[tauri::command]
pub async fn probe_connection(core: State<'_, Arc<Core>>, mut config: Config, target: String, token: Option<String>) -> Result<Vec<CheckRow>, String> {
    match target.as_str() {
        "tracker" => {
            config.tracker.url = crate::clean_url(&config.tracker.url)?;
            config.tracker.email = config.tracker.email.trim().into();
            // Bağ kayıtlı ayardan okunur; arayüzden gelen config'teki `token_origin` güvenilmez.
            let bound_to = core.config.lock().unwrap().tracker.token_origin.clone();
            let token = pick_token(token, providers::binding_matches(&bound_to, &config.tracker.kind, &config.tracker.url), providers::tracker_token)?;
            let tracker = providers::build_tracker_with(&core.client, &config, token)?;
            Ok(check_rows(tracker.probe().await))
        }
        "host" => {
            if config.host.kind == HostKind::GitHub && config.host.url.trim().is_empty() { config.host.url = "https://github.com".into(); }
            config.host.url = crate::clean_url(&config.host.url)?;
            config.host.repo = config.host.repo.trim().trim_matches('/').to_string();
            let bound_to = core.config.lock().unwrap().host.token_origin.clone();
            let token = pick_token(token, providers::binding_matches(&bound_to, &config.host.kind, &config.host.url), providers::host_token)?;
            let host = providers::build_host_with(&core.client, &config, token)?;
            Ok(check_rows(host_checks(host.as_ref(), &config).await))
        }
        other => Err(format!("Bilinmeyen bağlantı hedefi: {other}")),
    }
}

pub fn valid_locale(locale: &str) -> bool { matches!(locale, "tr" | "en") }

/// Dil seçimi diğer ayarların doğrulamasını beklemez. config.json henüz yoksa (ilk açılış) yalnız bellekte tutulur;
/// sihirbazın kaydı onu da yazar.
#[tauri::command]
pub fn set_ui_locale(core: State<'_, Arc<Core>>, locale: String) -> Result<crate::model::Dashboard, String> {
    if !valid_locale(&locale) { return Err(format!("Desteklenmeyen dil: {locale}")); }
    let config = {
        let mut config = core.config.lock().unwrap();
        config.ui.locale = locale;
        config.clone()
    };
    let path = core.data_dir.join("config.json");
    if path.is_file() { crate::save_json(&path, &config)?; }
    Ok(crate::snapshot(&core))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suggestion(kind: Option<HostKind>, url: &str, repo: &str) -> Option<RemoteSuggestion> {
        Some(RemoteSuggestion { kind, url: url.into(), repo: repo.into() })
    }

    #[test]
    fn remote_forms_map_to_host_suggestions() {
        assert_eq!(parse_remote("https://github.com/acme/app.git"), suggestion(Some(HostKind::GitHub), "https://github.com", "acme/app"));
        assert_eq!(parse_remote("git@github.com:acme/app.git\n"), suggestion(Some(HostKind::GitHub), "https://github.com", "acme/app"));
        assert_eq!(parse_remote("git@github.com-work:acme/app"), suggestion(Some(HostKind::GitHub), "https://github.com", "acme/app"));
        assert_eq!(parse_remote("https://oauth2:glpat-x@gitlab.example.com/group/sub/proj.git"), suggestion(Some(HostKind::GitLab), "https://gitlab.example.com", "group/sub/proj"));
        assert_eq!(parse_remote("ssh://git@gitlab.example.com:2222/group/proj.git"), suggestion(Some(HostKind::GitLab), "https://gitlab.example.com", "group/proj"));
        assert_eq!(parse_remote("https://github.acme.io:8443/team/app"), suggestion(Some(HostKind::GitHub), "https://github.acme.io:8443", "team/app"));
        assert_eq!(parse_remote("git@code.acme.io:team/app.git"), suggestion(None, "https://code.acme.io", "team/app"));
    }

    #[test]
    fn non_remotes_are_rejected() {
        for value in ["", "/srv/git/app.git", "C:\\repos\\app", "file:///srv/app.git", "https://github.com/acme", "git@github.com:app.git"] {
            assert_eq!(parse_remote(value), None, "{value}");
        }
    }

    #[test]
    fn credentials_are_removed_from_displayed_remote() {
        assert_eq!(redact_remote("https://oauth2:glpat-secret@gitlab.example.com/g/p.git"), "https://gitlab.example.com/g/p.git");
        assert_eq!(redact_remote("git@github.com:acme/app.git"), "git@github.com:acme/app.git");
    }

    #[test]
    fn origin_head_and_worktree_defaults() {
        assert_eq!(base_from_origin_head("origin/main\n"), "main");
        assert_eq!(base_from_origin_head(""), "");
        let root = default_worktree_root(Path::new("/work/app"));
        assert_eq!(Path::new(&root), Path::new("/work/app-worktrees"));
        assert!(!Path::new(&root).starts_with("/work/app/"));
    }

    #[test]
    fn typed_token_wins_and_missing_token_is_reported() {
        assert_eq!(pick_token(Some(" abc ".into()), true, || Ok("saved".into())), Ok("abc".into()));
        assert_eq!(pick_token(Some("  ".into()), true, || Ok("saved".into())), Ok("saved".into()));
        assert_eq!(pick_token(None, true, || Err("kasa".into())), Err("Token yok".into()));
        assert_eq!(pick_token(None, true, || Ok(String::new())), Err("Token yok".into()));
    }

    #[test]
    fn saved_token_is_not_read_for_unbound_target() {
        let read = std::cell::Cell::new(false);
        let result = pick_token(None, false, || { read.set(true); Ok("saved".into()) });
        assert_eq!(result, Err(providers::TOKEN_REBIND_ERROR.to_string()));
        assert!(!read.get(), "bağsız hedefte kasaya hiç bakılmaz");
        assert_eq!(pick_token(Some("yeni".into()), false, || Ok("saved".into())), Ok("yeni".into()), "yazılan belirteç her hedefte geçerli");
        // Sihirbaz deposu başka host önerse de kayıtlı bağ değişmez: arayüz config'i bağdan farklıysa eşleşmez.
        let mut saved = Config::default();
        providers::bind_tokens_if_missing(&mut saved);
        let mut ui = saved.clone();
        ui.host.url = "https://github.com".into();
        ui.host.kind = HostKind::GitHub;
        ui.host.token_origin = providers::token_binding(&HostKind::GitHub, "https://github.com").unwrap();
        assert!(!providers::binding_matches(&saved.host.token_origin, &ui.host.kind, &ui.host.url), "arayüzün kendi token_origin'i sayılmaz");
    }

    #[test]
    fn locales_are_limited_to_tr_and_en() {
        assert!(valid_locale("tr") && valid_locale("en"));
        assert!(!valid_locale("de") && !valid_locale(""));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("slipway-setup-{}-{}", tag, uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn repo_profile_is_reported_with_name_or_error() {
        let dir = temp_dir("profile");
        assert!(!profile_info(&dir).exists);
        fs::create_dir_all(dir.join(".slipway")).unwrap();
        fs::write(dir.join(profile::REPO_PROFILE), "name = \"acme\"\nlanguage = \"en\"\n").unwrap();
        let info = profile_info(&dir);
        assert!(info.exists && info.error.is_none() && info.path.ends_with(".slipway/profile.toml"));
        assert_eq!(info.name, "acme");
        assert!(info.preview.contains("language"));
        fs::write(dir.join(profile::REPO_PROFILE), "nmae = \"typo\"\n").unwrap();
        let info = profile_info(&dir);
        assert!(info.exists && info.error.is_some());
        fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn inspect_repo_reads_origin_identity_and_profile() {
        let dir = temp_dir("repo");
        let run = |args: &[&str]| { assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success(), "{args:?}"); };
        run(&["init", "-q"]);
        run(&["remote", "add", "origin", "https://x:secret@gitlab.example.com/team/app.git"]);
        run(&["config", "user.name", "Ada"]);
        run(&["config", "user.email", "ada@example.com"]);
        let info = inspect_repo(dir.to_string_lossy().to_string()).await;
        assert!(info.exists && info.is_repo);
        assert_eq!(info.suggestion, suggestion(Some(HostKind::GitLab), "https://gitlab.example.com", "team/app"));
        assert_eq!(info.remote, "https://gitlab.example.com/team/app.git");
        assert_eq!((info.author_name.as_str(), info.author_email.as_str()), ("Ada", "ada@example.com"));
        assert!(!info.profile.exists);
        assert!(!Path::new(&info.worktree_root).starts_with(&dir));
        let missing = inspect_repo(dir.join("yok").to_string_lossy().to_string()).await;
        assert!(!missing.exists && !missing.is_repo);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn agent_detection_lists_all_four_clis() {
        let mut config = Config::default();
        config.agent.backends.gemini.path = "/yok/gemini".into();
        let agents = agents_on(&config);
        assert_eq!(agents.iter().map(|a| a.id).collect::<Vec<_>>(), ["claude", "codex", "gemini", "opencode"]);
        let gemini = agents.iter().find(|a| a.id == "gemini").unwrap();
        assert!(!gemini.found && gemini.path.is_empty());
    }

    #[test]
    fn check_rows_carry_stable_codes() {
        let row = |name: &str| serde_json::to_value(check_rows(vec![CheckResult { name: name.into(), ok: true, detail: "d".into() }])).unwrap()[0].clone();
        assert_eq!(row("GitLab MR okuma")["code"], "host_read");
        assert_eq!(row("GitHub PR okuma")["code"], "host_read");
        assert_eq!(row("GitHub kullanıcılar")["code"], "host_users");
        assert_eq!(row("Jira API")["code"], "tracker_api");
        assert_eq!(row("Proje profili")["code"], "profile");
        assert_eq!(row("Jira alanları")["code"], "tracker_fields");
        assert_eq!(row("Gemini CLI")["code"], "agent_cli");
        let unknown = row("Başka satır");
        assert_eq!(unknown["code"], "");
        assert_eq!((unknown["name"].as_str(), unknown["ok"].as_bool(), unknown["detail"].as_str()), (Some("Başka satır"), Some(true), Some("d")));
    }

    #[test]
    fn tracker_factory_accepts_a_typed_token() {
        let client = reqwest::Client::new();
        let mut config = Config::default();
        config.tracker.url = "https://jira.example.com".into();
        config.tracker.kind = crate::model::TrackerKind::JiraCloud;
        assert!(providers::build_tracker_with(&client, &config, "t".into()).is_err(), "Jira Cloud e-postasız kurulmamalı");
        config.tracker.email = "ada@example.com".into();
        let tracker = providers::build_tracker_with(&client, &config, "t".into()).ok().expect("kurulmalı");
        assert_eq!(tracker.kind(), crate::model::TrackerKind::JiraCloud);
        config.host.kind = HostKind::GitHub;
        config.host.url = "https://github.com".into();
        config.host.repo = "acme/app".into();
        assert_eq!(providers::build_host_with(&client, &config, "t".into()).ok().expect("kurulmalı").kind(), HostKind::GitHub);
    }
}
