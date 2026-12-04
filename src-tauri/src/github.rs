//! GitHub API (github.com ve GitHub Enterprise Server): pull request, GitHub Actions ve check run sorguları.
//!
//! Eşlemeler GitLab akışının kullandığı sağlayıcıdan bağımsız sözlüğe yapılır:
//! - Check koşusu (`CheckRun`) bir commit'in bütün workflow koşuları ve Actions dışı check run'larının toplamıdır;
//!   kimliği o commit'in en yeni workflow koşusunun kimliğidir (yoksa en yeni check run).
//! - Job hata sebebi kalıcı kayıtta GitLab'ın da kullandığı nötr adlarla tutulur (`script_failure`,
//!   `runner_system_failure`, `job_execution_timeout`); state.json'dan sürdürmede sınıflama aynı kalır.
//! - Birleştirme durumu (`merge_detail`) arayüzün tanıdığı adlara çevrilir (`mergeable`, `conflict`, `need_rebase` ...).

use crate::domain::*;
use crate::gitlab::{ci_failure_is_infra, host_error, issue_ids_in, primary_issue_ids, transport_error};
use crate::model::{CheckResult, Config};
use crate::providers::{BoxFuture, CodeHost, HostCapabilities, HostKind, NewChange};
use crate::rules::{strip_ansi, tail_chars};
use reqwest::Method;
use serde_json::{json, Value};
use std::{borrow::Borrow, collections::HashMap, sync::Mutex, time::Duration};

pub const API_VERSION: &str = "2022-11-28";
/// İstemci kimliği: ürün adı ve sürüm (lib.rs `USER_AGENT` ile aynı biçim).
const USER_AGENT: &str = concat!("Slipway/", env!("CARGO_PKG_VERSION"));

/// `host.url` → (API kökü, web kökü). Boş ya da github.com ise api.github.com; diğerleri Enterprise Server (`{url}/api/v3`).
pub fn endpoints(url: &str) -> (String, String) {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix("/api/v3").unwrap_or(url);
    match url {
        "" | "https://github.com" | "https://www.github.com" | "https://api.github.com" =>
            ("https://api.github.com".into(), "https://github.com".into()),
        other => (format!("{}/api/v3", other), other.to_string()),
    }
}

/// Uygulamada istemciyi sahiplenir (`Arc<dyn CodeHost>`); testler ödünç istemciyle kurabilir.
pub struct GitHub<C = reqwest::Client> {
    pub client: C,
    /// API kökü (`https://api.github.com` ya da `{ghes}/api/v3`).
    pub api: String,
    /// Web kökü (bağlantılar ve arama adresi için).
    pub web: String,
    /// `sahip/depo`.
    pub repo: String,
    pub token: String,
    /// Push'tan hemen sonra PR açılışı dalı tanımazsa denemeler arası bekleme.
    pub retry_delay: Duration,
    /// Check koşusu kimliği → commit (her `check`/`check_jobs` çağrısında yeniden aranmasın).
    shas: Mutex<HashMap<u64, String>>,
}

impl<C: Borrow<reqwest::Client>> GitHub<C> {
    pub fn new(client: C, config: &Config, token: String) -> Self {
        let (api, web) = endpoints(&config.host.url);
        Self::with_endpoints(client, api, web, &config.host.repo, token)
    }

    pub fn with_endpoints(client: C, api: String, web: String, repo: &str, token: String) -> Self {
        Self { client, api, web, repo: repo.trim().trim_matches('/').to_string(), token, retry_delay: Duration::from_secs(5), shas: Mutex::new(HashMap::new()) }
    }

    fn repo_url(&self, path: &str) -> String { format!("{}/repos/{}{}", self.api, self.repo, path) }
    fn owner(&self) -> &str { self.repo.split('/').next().unwrap_or_default() }

    fn request(&self, method: Method, url: &str) -> reqwest::RequestBuilder {
        self.client.borrow().request(method, url).bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
    }

    async fn send(&self, builder: reqwest::RequestBuilder, path: &str) -> Result<Value, HostError> {
        let response = builder.send().await.map_err(|e| host_error(transport_error(&e)))?;
        let status = response.status();
        // Durum gövdeden önce: ara sunucunun HTML 502 sayfası da durum koduyla bildirilsin.
        if !status.is_success() {
            let limited = rate_limit_headers(response.headers());
            let body = response.text().await.unwrap_or_default();
            return Err(api_error(status, path, &body, limited));
        }
        let text = response.text().await.map_err(|e| host_error(transport_error(&e)))?;
        if text.trim().is_empty() { return Ok(Value::Null); }
        serde_json::from_str(&text).map_err(|e| host_error(format!("{}: GitHub yanıtı çözülemedi ({}): {}", crate::rules::TRANSIENT_READ_MARK, path, e)))
    }

    async fn get_repo(&self, path: &str, query: &[(&str, String)]) -> Result<Value, HostError> {
        self.send(self.request(Method::GET, &self.repo_url(path)).query(query), path).await
    }

    fn remember(&self, id: u64, sha: &str) { self.shas.lock().unwrap().insert(id, sha.to_string()); }

    pub async fn find_open_pr(&self, branch: &str) -> Result<Option<ChangeRequest>, HostError> {
        let list = self.get_repo("/pulls", &[("state", "open".into()), ("head", format!("{}:{}", self.owner(), branch)), ("per_page", "10".into())]).await?;
        match list.as_array().and_then(|l| l.first()).and_then(|pr| pr["number"].as_u64()) {
            // Liste yanıtında birleştirilebilirlik yok; ayrıntı okunur.
            Some(number) => Ok(Some(self.pr(number).await?)),
            None => Ok(None),
        }
    }

    /// Push'tan hemen sonra GitHub dalı birkaç saniye geç tanıyabilir (422, `head` geçersiz); bekleyip tekrar dener.
    pub async fn create_pr(&self, change: &NewChange<'_>) -> Result<ChangeRequest, HostError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.create_pr_once(change).await {
                Err(error) if attempt < 8 && head_not_ready(&error.message) => tokio::time::sleep(self.retry_delay).await,
                other => return other,
            }
        }
    }

    async fn create_pr_once(&self, change: &NewChange<'_>) -> Result<ChangeRequest, HostError> {
        let pr = self.send(self.request(Method::POST, &self.repo_url("/pulls")).json(&new_pr_body(change)), "/pulls").await
            .map_err(|e| HostError { message: format!("Dal gönderildi, PR açılamadı: {}", e.message), ..e })?;
        let number = pr["number"].as_u64().ok_or_else(|| host_error("PR numarası yanıtta eksik.".into()))?;
        pr["html_url"].as_str().ok_or_else(|| host_error("PR URL yanıtı eksik.".into()))?;
        self.request_people(number, change).await;
        Ok(change_request_from_pr(&pr, None))
    }

    /// İnceleyen ve atanan PR açıldıktan sonra ayrı uçlarla eklenir. PR açılmış olduğundan hata akışı durdurmaz;
    /// geçersiz kullanıcı adı bağlantı denetiminde (`user_name`) görünür.
    async fn request_people(&self, number: u64, change: &NewChange<'_>) {
        let (users, teams) = split_reviewers(change.reviewer_ids);
        if !users.is_empty() || !teams.is_empty() {
            let path = format!("/pulls/{}/requested_reviewers", number);
            let body = json!({ "reviewers": users, "team_reviewers": teams });
            if let Err(error) = self.send(self.request(Method::POST, &self.repo_url(&path)).json(&body), &path).await {
                eprintln!("PR #{} inceleyenleri eklenemedi: {}", number, error);
            }
        }
        let assignees: Vec<String> = change.assignee_ids.iter().map(|id| clean_login(id)).filter(|id| !id.is_empty()).collect();
        if !assignees.is_empty() {
            let path = format!("/issues/{}/assignees", number);
            if let Err(error) = self.send(self.request(Method::POST, &self.repo_url(&path)).json(&json!({ "assignees": assignees })), &path).await {
                eprintln!("PR #{} atananları eklenemedi: {}", number, error);
            }
        }
    }

    pub async fn update_pr_description(&self, number: u64, description: &str) -> Result<(), HostError> {
        let path = format!("/pulls/{}", number);
        self.send(self.request(Method::PATCH, &self.repo_url(&path)).json(&json!({ "body": description })), &path).await
            .map(|_| ()).map_err(|e| HostError { message: format!("PR açıklaması güncellenemedi: {}", e.message), ..e })
    }

    pub async fn pr(&self, number: u64) -> Result<ChangeRequest, HostError> {
        let pr = self.get_repo(&format!("/pulls/{}", number), &[]).await?;
        let head = match pr["head"]["sha"].as_str() {
            Some(sha) if !sha.is_empty() => self.checks_for_sha(sha).await?,
            _ => None,
        };
        Ok(change_request_from_pr(&pr, head))
    }

    async fn workflow_runs(&self, query: &[(&str, String)]) -> Result<Vec<Value>, HostError> {
        Ok(self.get_repo("/actions/runs", query).await?["workflow_runs"].as_array().cloned().unwrap_or_default())
    }

    /// Commit'in Actions dışı uygulamalardan gelen dahil bütün check run'ları. Belirtecin Checks okuma izni yoksa
    /// (403/404) boş sayılır: Actions koşuları yine okunur.
    async fn commit_check_runs(&self, sha: &str) -> Result<Vec<Value>, HostError> {
        match self.get_repo(&format!("/commits/{}/check-runs", sha), &[("per_page", "100".into())]).await {
            Ok(value) => Ok(value["check_runs"].as_array().cloned().unwrap_or_default()),
            Err(error) if matches!(error.kind, HostErrorKind::PermissionDenied | HostErrorKind::NotFound) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Bir commit'in toplu check durumu (workflow koşuları + Actions dışı check run'lar).
    async fn checks_for_sha(&self, sha: &str) -> Result<Option<CheckRun>, HostError> {
        let runs = self.workflow_runs(&[("head_sha", sha.into()), ("per_page", "100".into())]).await?;
        let checks = self.commit_check_runs(sha).await?;
        let run = aggregate(sha, &runs, &checks, &self.web, &self.repo);
        if let Some(run) = &run { self.remember(run.id, sha); }
        Ok(run)
    }

    /// Check kimliğinin commit'i: önbellek, yoksa workflow koşusu, o da yoksa check run.
    async fn sha_of(&self, id: u64) -> Result<Option<String>, HostError> {
        if let Some(sha) = self.shas.lock().unwrap().get(&id).cloned() { return Ok(Some(sha)); }
        let found = match self.get_repo(&format!("/actions/runs/{}", id), &[]).await {
            Ok(run) => run["head_sha"].as_str().map(str::to_owned),
            Err(error) if error.kind == HostErrorKind::NotFound =>
                self.get_repo(&format!("/check-runs/{}", id), &[]).await?["head_sha"].as_str().map(str::to_owned),
            Err(error) => return Err(error),
        };
        if let Some(sha) = &found { self.remember(id, sha); }
        Ok(found)
    }

    /// PR'ın dalındaki koşular commit başına toplanır (yeni→eski); PR başı ayrıca check run'larıyla birlikte okunur.
    pub async fn pr_checks(&self, number: u64) -> Result<Vec<CheckRun>, HostError> {
        let pr = self.get_repo(&format!("/pulls/{}", number), &[]).await?;
        let branch = pr["head"]["ref"].as_str().unwrap_or_default().to_string();
        let mut list = if branch.is_empty() { Vec::new() } else {
            group_runs(&self.workflow_runs(&[("branch", branch), ("per_page", "50".into())]).await?, &self.web, &self.repo)
        };
        if let Some(head) = pr["head"]["sha"].as_str().filter(|s| !s.is_empty()) {
            if let Some(fresh) = self.checks_for_sha(head).await? {
                list.retain(|c| c.sha.as_deref() != Some(head));
                list.push(fresh);
            }
        }
        list.sort_by(|a, b| b.id.cmp(&a.id));
        for check in &list { if let Some(sha) = &check.sha { self.remember(check.id, sha); } }
        Ok(list)
    }

    /// Bir dalın son koşuları commit başına toplanmış hâlde (yeni→eski); taban dal karşılaştırması için.
    pub async fn branch_runs(&self, branch: &str) -> Result<Vec<CheckRun>, HostError> {
        let list = group_runs(&self.workflow_runs(&[("branch", branch.into()), ("per_page", "30".into())]).await?, &self.web, &self.repo);
        for check in &list { if let Some(sha) = &check.sha { self.remember(check.id, sha); } }
        Ok(list)
    }

    pub async fn check_run(&self, id: u64) -> Result<Option<CheckRun>, HostError> {
        match self.sha_of(id).await? { Some(sha) => self.checks_for_sha(&sha).await, None => Ok(None) }
    }

    /// Commit'in bütün workflow koşularının (son deneme) job'ları ve Actions dışı check run'lar. Düşen job'ların
    /// açıklamaları (annotation) okunur: runner kesintisi metni altyapı sayılır.
    pub async fn jobs(&self, id: u64) -> Result<Vec<CheckJob>, HostError> {
        let Some(sha) = self.sha_of(id).await? else { return Ok(Vec::new()) };
        let runs = self.workflow_runs(&[("head_sha", sha.clone()), ("per_page", "100".into())]).await?;
        let mut raw: Vec<(Value, String)> = Vec::new();
        for run in runs.iter().filter(|r| r["head_sha"].as_str() == Some(sha.as_str())) {
            let Some(run_id) = run["id"].as_u64() else { continue };
            let stage = run["name"].as_str().unwrap_or_default().to_string();
            let list = self.get_repo(&format!("/actions/runs/{}/jobs", run_id), &[("filter", "latest".into()), ("per_page", "100".into())]).await?;
            for job in list["jobs"].as_array().cloned().unwrap_or_default() { raw.push((job, stage.clone())); }
        }
        for check in self.commit_check_runs(&sha).await?.into_iter().filter(|c| c["app"]["slug"].as_str() != Some("github-actions")) {
            let stage = check["app"]["slug"].as_str().unwrap_or("check").to_string();
            raw.push((check, stage));
        }
        let mut jobs = Vec::new();
        let mut annotated = 0;
        for (job, stage) in raw {
            let failed = ci_status(job["status"].as_str(), job["conclusion"].as_str()) == CiStatus::Failed;
            let notes = if failed && annotated < 10 {
                annotated += 1;
                match job["id"].as_u64() {
                    Some(job_id) => self.get_repo(&format!("/check-runs/{}/annotations", job_id), &[]).await.ok().map(|v| annotation_text(&v)),
                    None => None,
                }
            } else { None };
            jobs.push(check_job_from(&job, &stage, notes.as_deref()));
        }
        Ok(jobs)
    }

    /// Job logu: API 302 ile süreli bir indirme adresine yönlendirir. İstemci yönlendirmeyi izlemezse elle izlenir
    /// (belirteç indirme adresine gönderilmez).
    pub async fn job_logs(&self, job_id: u64, max_chars: usize) -> Result<String, HostError> {
        let path = format!("/actions/jobs/{}/logs", job_id);
        let mut response = self.request(Method::GET, &self.repo_url(&path)).send().await.map_err(|e| host_error(transport_error(&e)))?;
        if response.status().is_redirection() {
            let location = response.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()).map(str::to_owned)
                .ok_or_else(|| host_error(format!("Job logu alınamadı: GitHub HTTP {} yönlendirme adresi yok", response.status())))?;
            response = self.client.borrow().get(location).header(reqwest::header::USER_AGENT, USER_AGENT).send().await.map_err(|e| host_error(transport_error(&e)))?;
        }
        let status = response.status();
        if !status.is_success() {
            let limited = rate_limit_headers(response.headers());
            let body = response.text().await.unwrap_or_default();
            let error = api_error(status, &path, &body, limited);
            return Err(HostError { message: format!("Job logu alınamadı: {}", error.message), ..error });
        }
        let text = response.text().await.map_err(|e| host_error(transport_error(&e)))?;
        Ok(tail_chars(&strip_ansi(&strip_log_timestamps(&text)), max_chars))
    }

    /// Tek job'u (ve ona bağlı job'ları) yeniden koşturur: `POST /actions/jobs/{id}/rerun`. Yanıt gövdesizdir; yeni
    /// job kimliği aynı koşunun son denemesinden aynı adla okunur, bulunamazsa eski kimlik döner (izleyici yeni job'u
    /// adıyla ve büyük kimliğiyle de tanır).
    pub async fn rerun_job(&self, job_id: u64) -> RetryAttempt {
        let unknown = |error: String| RetryAttempt { attempt: JobRetry::Unknown { old: job_id, error }, permission_sticky: false };
        let response = match self.request(Method::POST, &self.repo_url(&format!("/actions/jobs/{}/rerun", job_id))).send().await {
            Ok(response) => response,
            Err(error) => return unknown(error.to_string()),
        };
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let message = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["message"].as_str().map(str::to_owned)).unwrap_or_default();
        match classify_retry_response(Some(status.as_u16()), &body) {
            crate::rules::RetryResponse::NoPermission => return RetryAttempt {
                attempt: JobRetry::NoPermission { old: job_id, error: format!("HTTP {} {}", status, body) }, permission_sticky: permission_denial_is_sticky(&body) },
            crate::rules::RetryResponse::Rejected => return RetryAttempt { attempt: JobRetry::Rejected { old: job_id, error: format!("HTTP {} {}", status, message) }, permission_sticky: false },
            crate::rules::RetryResponse::Unknown => return unknown(format!("HTTP {} {}", status, message)),
            crate::rules::RetryResponse::Ok => {}
        }
        let new = self.rerun_job_id(job_id).await.unwrap_or(job_id);
        RetryAttempt { attempt: JobRetry::Retried { old: job_id, new }, permission_sticky: false }
    }

    async fn rerun_job_id(&self, old: u64) -> Option<u64> {
        let job = self.get_repo(&format!("/actions/jobs/{}", old), &[]).await.ok()?;
        let (run_id, name) = (job["run_id"].as_u64()?, job["name"].as_str()?.to_string());
        let list = self.get_repo(&format!("/actions/runs/{}/jobs", run_id), &[("filter", "latest".into()), ("per_page", "100".into())]).await.ok()?;
        list["jobs"].as_array()?.iter().find(|j| j["name"].as_str() == Some(name.as_str()) && j["id"].as_u64().is_some_and(|id| id != old)).and_then(|j| j["id"].as_u64())
    }

    /// GitHub'da PR için yeni koşu açılamaz (workflow_dispatch ayrı tetik ister). Yeniden başlatma isteyen akış
    /// yollarında PR başının düşmüş/iptal workflow koşularının düşen job'ları yeniden koşturulur
    /// (`POST /actions/runs/{id}/rerun-failed-jobs`). `can_create_pipeline` yine false: elle yeni koşu yolu kapalı.
    pub async fn rerun_failed_runs(&self, number: u64) -> Result<CheckRun, CheckCreateError> {
        let pr = self.get_repo(&format!("/pulls/{}", number), &[]).await.map_err(CheckCreateError::Other)?;
        let sha = pr["head"]["sha"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| CheckCreateError::Other(host_error("PR başı okunamadı.".into())))?.to_string();
        let runs = self.workflow_runs(&[("head_sha", sha.clone()), ("per_page", "100".into())]).await.map_err(CheckCreateError::Other)?;
        let failed: Vec<u64> = runs.iter()
            .filter(|r| r["head_sha"].as_str() == Some(sha.as_str()))
            .filter(|r| matches!(ci_status(r["status"].as_str(), r["conclusion"].as_str()), CiStatus::Failed | CiStatus::Canceled))
            .filter_map(|r| r["id"].as_u64()).collect();
        if failed.is_empty() {
            return Err(CheckCreateError::Other(HostError { kind: HostErrorKind::Fatal,
                message: "GitHub'da PR için yeni koşu açılamıyor; yeniden çalıştırılacak düşmüş Actions koşusu da yok.".into() }));
        }
        for id in &failed {
            let path = format!("/actions/runs/{}/rerun-failed-jobs", id);
            let response = self.request(Method::POST, &self.repo_url(&path)).send().await
                .map_err(|e| CheckCreateError::Other(host_error(transport_error(&e))))?;
            let status = response.status();
            let limited = rate_limit_headers(response.headers());
            let body = response.text().await.unwrap_or_default();
            if status.is_success() { continue; }
            if !limited && !body.to_lowercase().contains("rate limit") && (matches!(status.as_u16(), 401 | 403) || permission_denial_is_sticky(&body)) {
                return Err(CheckCreateError::NoPermission { status: status.as_u16(), body });
            }
            return Err(CheckCreateError::Other(api_error(status, &path, &body, limited)));
        }
        let mut run = self.checks_for_sha(&sha).await.ok().flatten().unwrap_or(CheckRun {
            id: failed.iter().copied().max().unwrap_or_default(), sha: Some(sha.clone()), status: CiStatus::Pending,
            web_url: format!("{}/{}/commit/{}/checks", self.web, self.repo, sha), updated_at: String::new() });
        run.status = CiStatus::Pending;
        Ok(run)
    }

    /// Son güncellenen 100 PR'dan iş kodu → PR bağlantısı. Başlık ve dal adında `ABC-123` aranır; açık PR öncelikli.
    pub async fn pr_links_by_issue(&self) -> Result<HashMap<String, ChangeLink>, HostError> {
        let list = self.get_repo("/pulls", &[("state", "all".into()), ("sort", "updated".into()), ("direction", "desc".into()), ("per_page", "100".into())]).await?;
        let mut map: HashMap<String, ChangeLink> = HashMap::new();
        for pr in list.as_array().cloned().unwrap_or_default() {
            let title = pr["title"].as_str().unwrap_or_default();
            let branch = pr["head"]["ref"].as_str().unwrap_or_default();
            let base = ChangeLink {
                number: pr["number"].as_u64().unwrap_or_default(),
                url: match pr["html_url"].as_str() { Some(u) => u.to_string(), None => continue },
                state: pr_state(&pr), check_status: None, mergeable: None, merge_detail: None, primary: false,
            };
            let primary = primary_issue_ids(title, branch);
            for id in issue_ids_in(&format!("{} {}", title, branch)) {
                let link = ChangeLink { primary: primary.contains(&id), ..base.clone() };
                match map.get_mut(&id) {
                    None => { map.insert(id, link); }
                    Some(entry) => if entry.state != CrState::Open && (link.state == CrState::Open || (!entry.primary && link.primary)) { *entry = link; },
                }
            }
        }
        let open: Vec<u64> = { let mut v: Vec<u64> = map.values().filter(|l| l.state == CrState::Open).map(|l| l.number).collect(); v.sort(); v.dedup(); v };
        for number in open {
            if let Ok(detail) = self.pr(number).await {
                for link in map.values_mut().filter(|l| l.number == number) {
                    link.check_status = detail.head_status.clone();
                    link.mergeable = Some(detail.mergeable.clone());
                    link.merge_detail = detail.merge_detail.clone();
                }
            }
        }
        Ok(map)
    }

    /// Ayardaki kullanıcı adı (ya da `kurum/ekip`) GitHub'da var mı; görünen ad döner.
    pub async fn user(&self, id: &str) -> Result<String, HostError> {
        let login = clean_login(id);
        if !valid_reviewer(&login) { return Err(host_error(format!("GitHub kullanıcı adı geçersiz: {}", id))); }
        if let Some((org, team)) = login.split_once('/') {
            let path = format!("/orgs/{}/teams/{}", org, team);
            let value = self.send(self.request(Method::GET, &format!("{}{}", self.api, path)), &path).await?;
            return Ok(format!("ekip {}", value["name"].as_str().unwrap_or(team)));
        }
        let path = format!("/users/{}", login);
        let value = self.send(self.request(Method::GET, &format!("{}{}", self.api, path)), &path).await?;
        Ok(value["login"].as_str().unwrap_or("?").to_string())
    }

    /// Squash ve dal silme GitHub'da PR açılışında değil birleştirmede, depo ayarıyla uygulanır. Slipway birleştirme
    /// yapmadığı için yalnız bağlantı denetiminde depo ayarıyla uyuşmazlık bildirilir.
    pub async fn merge_settings(&self, squash: bool, delete_source_branch: bool) -> CheckResult {
        let name = "GitHub birleştirme ayarı".to_string();
        let repo = match self.get_repo("", &[]).await {
            Ok(repo) => repo,
            Err(error) => return CheckResult { name, ok: false, detail: error.to_string() },
        };
        if repo["allow_squash_merge"].is_null() && repo["delete_branch_on_merge"].is_null() {
            return CheckResult { name, ok: true, detail: "Depo birleştirme ayarı okunamadı; squash ve dal silme birleştiren kişiye kalır".into() };
        }
        let mut problems = Vec::new();
        if squash && repo["allow_squash_merge"].as_bool() == Some(false) { problems.push("squash birleştirme depoda kapalı"); }
        if delete_source_branch && repo["delete_branch_on_merge"].as_bool() == Some(false) { problems.push("birleşince dal silme depoda kapalı"); }
        if problems.is_empty() {
            CheckResult { name, ok: true, detail: "Squash ve dal silme birleştirmede depo ayarından uygulanır".into() }
        } else {
            CheckResult { name, ok: false, detail: format!("{}; birleştiren kişi elle seçmeli", problems.join(", ")) }
        }
    }
}

impl<C: Borrow<reqwest::Client> + Send + Sync> CodeHost for GitHub<C> {
    fn kind(&self) -> HostKind { HostKind::GitHub }
    fn capabilities(&self) -> HostCapabilities { HostCapabilities { can_retry_single_job: true, can_create_pipeline: false } }
    fn find_open_change<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Option<ChangeRequest>, HostError>> { Box::pin(self.find_open_pr(branch)) }
    fn create_change<'a>(&'a self, change: NewChange<'a>) -> BoxFuture<'a, Result<ChangeRequest, HostError>> {
        Box::pin(async move { self.create_pr(&change).await })
    }
    fn update_change_description<'a>(&'a self, number: u64, description: &'a str) -> BoxFuture<'a, Result<(), HostError>> { Box::pin(self.update_pr_description(number, description)) }
    fn change(&self, number: u64) -> BoxFuture<'_, Result<ChangeRequest, HostError>> { Box::pin(self.pr(number)) }
    fn change_checks(&self, number: u64) -> BoxFuture<'_, Result<Vec<CheckRun>, HostError>> { Box::pin(self.pr_checks(number)) }
    fn branch_checks<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Vec<CheckRun>, HostError>> { Box::pin(self.branch_runs(branch)) }
    fn check(&self, id: u64) -> BoxFuture<'_, Result<Option<CheckRun>, HostError>> { Box::pin(self.check_run(id)) }
    fn check_jobs(&self, id: u64) -> BoxFuture<'_, Result<Vec<CheckJob>, HostError>> { Box::pin(self.jobs(id)) }
    fn job_log(&self, job_id: u64, max_chars: usize) -> BoxFuture<'_, Result<String, HostError>> { Box::pin(self.job_logs(job_id, max_chars)) }
    fn retry_job(&self, job_id: u64) -> BoxFuture<'_, RetryAttempt> { Box::pin(self.rerun_job(job_id)) }
    fn create_change_check(&self, number: u64) -> BoxFuture<'_, Result<CheckRun, CheckCreateError>> { Box::pin(self.rerun_failed_runs(number)) }
    fn change_links_by_issue(&self) -> BoxFuture<'_, Result<HashMap<String, ChangeLink>, HostError>> { Box::pin(self.pr_links_by_issue()) }
    fn user_name<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String, HostError>> { Box::pin(self.user(id)) }
    fn merge_settings_note(&self, squash: bool, delete_source_branch: bool) -> BoxFuture<'_, Option<CheckResult>> {
        Box::pin(async move { Some(self.merge_settings(squash, delete_source_branch).await) })
    }
}

// ── Saf eşlemeler ──────────────────────────────────────────────────────────

/// Hız sınırı başlıkları: kalan istek 0 ya da `retry-after` varsa 403/429 geçicidir.
fn rate_limit_headers(headers: &reqwest::header::HeaderMap) -> bool {
    headers.get("x-ratelimit-remaining").and_then(|v| v.to_str().ok()) == Some("0") || headers.contains_key(reqwest::header::RETRY_AFTER)
}

/// HTTP hata yanıtı → `HostError`. 401/403 yetki reddi, 404 bulunamadı, 422 kalıcı; 5xx/408/429 ve hız sınırına
/// takılan 403 geçici. Metin GitLab'ınkiyle aynı kalıpta (`... HTTP {durum} ({yol}): {mesaj}`); sınıflama metinden de okunur.
pub fn api_error(status: reqwest::StatusCode, path: &str, body: &str, rate_limited: bool) -> HostError {
    let value = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let mut message = value["message"].as_str().unwrap_or_default().to_string();
    if let Some(errors) = value.get("errors").filter(|e| !e.is_null()) { message.push(' '); message.push_str(&errors.to_string()); }
    let limited = matches!(status.as_u16(), 403 | 429) && (rate_limited || message.to_lowercase().contains("rate limit"));
    let mut error = host_error(format!("GitHub HTTP {} ({}): {}", status, path, message.trim()));
    if limited { error.kind = HostErrorKind::Transient; }
    error
}

/// PR açılışında dal henüz tanınmadı (422, `head` alanı geçersiz).
fn head_not_ready(message: &str) -> bool {
    message.contains("HTTP 422") && message.contains("\"field\":\"head\"") && message.contains("invalid")
}

/// PR açma gövdesi. Squash ve kaynak dalı silme GitHub'da açılışta verilemez (birleştirmede depo ayarı geçerli).
pub fn new_pr_body(change: &NewChange<'_>) -> Value {
    json!({ "title": change.title, "head": change.source_branch, "base": change.target_branch, "body": change.description, "draft": false })
}

fn clean_login(id: &str) -> String { id.trim().trim_start_matches('@').to_string() }

/// GitHub kullanıcı adı: 1-39 karakter, harf/rakam ve tek tire; tireyle başlayıp bitmez.
pub fn valid_login(login: &str) -> bool {
    let login = login.trim().trim_start_matches('@');
    !login.is_empty() && login.len() <= 39 && !login.starts_with('-') && !login.ends_with('-') && !login.contains("--")
        && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// İnceleyen: kullanıcı adı ya da `kurum/ekip-kısa-adı`.
pub fn valid_reviewer(value: &str) -> bool {
    let value = value.trim().trim_start_matches('@');
    match value.split_once('/') {
        Some((org, team)) => valid_login(org) && !team.is_empty() && team.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        None => valid_login(value),
    }
}

/// Ayardaki inceleyenler → (kullanıcılar, ekip kısa adları).
fn split_reviewers(ids: &[String]) -> (Vec<String>, Vec<String>) {
    let mut users = Vec::new();
    let mut teams = Vec::new();
    for id in ids.iter().map(|id| clean_login(id)).filter(|id| !id.is_empty()) {
        match id.split_once('/') { Some((_, team)) => teams.push(team.to_string()), None => users.push(id) }
    }
    (users, teams)
}

fn pr_state(pr: &Value) -> CrState {
    let merged = pr["merged"].as_bool().unwrap_or(false) || pr["merged_at"].is_string();
    match (pr["state"].as_str(), merged) {
        (_, true) => CrState::Merged,
        (Some("open"), _) => CrState::Open,
        (Some("closed"), _) => CrState::Closed,
        (other, _) => CrState::Other(other.unwrap_or_default().into()),
    }
}

/// `mergeable` + `mergeable_state` → (Mergeable, arayüzün tanıdığı ayrıntı adı). `mergeable` null ise GitHub hâlâ
/// hesaplıyordur: `Checking`.
pub fn mergeable_of(pr: &Value) -> (Mergeable, Option<String>) {
    if pr_state(pr) != CrState::Open { return (Mergeable::Blocked("not_open".into()), Some("not_open".into())); }
    if pr["mergeable"].is_null() { return (Mergeable::Checking, Some("checking".into())); }
    let state = pr["mergeable_state"].as_str().unwrap_or("unknown");
    let (mergeable, detail) = match state {
        "clean" | "has_hooks" => (Mergeable::Clean, "mergeable"),
        // Zorunlu olmayan check düşmüş; birleştirme yine mümkün. CI durumu ayrıca `head_status`'ta.
        "unstable" => (Mergeable::Clean, "unstable"),
        "dirty" => (Mergeable::Conflict, "conflict"),
        "behind" => (Mergeable::NeedsRebase, "need_rebase"),
        "blocked" => (Mergeable::Blocked("blocked".into()), "blocked"),
        "draft" => (Mergeable::Blocked("draft".into()), "draft_status"),
        "unknown" => (Mergeable::Checking, "checking"),
        other => (Mergeable::Blocked(other.into()), other),
    };
    (mergeable, Some(detail.to_string()))
}

pub fn change_request_from_pr(pr: &Value, head_check: Option<CheckRun>) -> ChangeRequest {
    let (mergeable, merge_detail) = mergeable_of(pr);
    let head_sha = pr["head"]["sha"].as_str().map(str::to_owned);
    ChangeRequest {
        number: pr["number"].as_u64().unwrap_or_default(),
        url: pr["html_url"].as_str().unwrap_or_default().into(),
        state: pr_state(pr),
        diff_head_sha: head_sha.clone(),
        head_sha,
        source_branch: pr["head"]["ref"].as_str().unwrap_or_default().into(),
        target_branch: pr["base"]["ref"].as_str().unwrap_or_default().into(),
        title: pr["title"].as_str().unwrap_or_default().into(),
        description: pr["body"].as_str().unwrap_or_default().into(),
        has_conflicts: pr["mergeable_state"].as_str() == Some("dirty") && pr["state"].as_str() == Some("open"),
        mergeable,
        head_status: head_check.as_ref().map(|c| c.status.clone()),
        head_check_sha: head_check.as_ref().and_then(|c| c.sha.clone()).unwrap_or_default(),
        head_check,
        merge_detail,
    }
}

/// Workflow koşusu, job ya da check run'ın `status` + `conclusion` alanları → `CiStatus`.
pub fn ci_status(status: Option<&str>, conclusion: Option<&str>) -> CiStatus {
    match status.unwrap_or_default() {
        "completed" => match conclusion.unwrap_or_default() {
            "success" => CiStatus::Success,
            "neutral" | "skipped" => CiStatus::Skipped,
            "failure" | "timed_out" | "startup_failure" | "action_required" => CiStatus::Failed,
            "cancelled" => CiStatus::Canceled,
            "" => CiStatus::Other("completed".into()),
            other => CiStatus::Other(other.into()),
        },
        "in_progress" => CiStatus::Running,
        "queued" | "requested" | "waiting" | "pending" => CiStatus::Pending,
        other => CiStatus::Other(other.into()),
    }
}

/// Birden çok workflow/check'in toplu durumu: biri düştüyse düştü; biri koşuyorsa koşuyor; sırada olan varsa
/// sırada; iptal varsa iptal; hepsi başarılı/atlandı/nötrse başarılı.
pub fn aggregate_status(items: &[CiStatus]) -> Option<CiStatus> {
    if items.is_empty() { return None; }
    let any = |f: &dyn Fn(&CiStatus) -> bool| items.iter().any(f);
    Some(if any(&|s| *s == CiStatus::Failed) { CiStatus::Failed }
        else if any(&|s| *s == CiStatus::Running) { CiStatus::Running }
        else if any(&|s| matches!(s, CiStatus::Pending | CiStatus::Created | CiStatus::WaitingForResource | CiStatus::Preparing | CiStatus::Scheduled)) { CiStatus::Pending }
        else if any(&|s| matches!(s, CiStatus::Canceled | CiStatus::Canceling)) { CiStatus::Canceled }
        else if let Some(other) = items.iter().find(|s| matches!(s, CiStatus::Other(_))) { other.clone() }
        else { CiStatus::Success })
}

/// Bir commit'in workflow koşuları ve Actions dışı check run'ları → tek check koşusu. Actions check run'ları
/// workflow koşusunun job'larıdır, iki kez sayılmaz.
pub fn aggregate(sha: &str, runs: &[Value], checks: &[Value], web: &str, repo: &str) -> Option<CheckRun> {
    let runs: Vec<&Value> = runs.iter().filter(|r| r["head_sha"].as_str() == Some(sha)).collect();
    let checks: Vec<&Value> = checks.iter().filter(|c| c["app"]["slug"].as_str() != Some("github-actions")).collect();
    let status_of = |v: &Value| ci_status(v["status"].as_str(), v["conclusion"].as_str());
    let statuses: Vec<CiStatus> = runs.iter().chain(checks.iter()).map(|v| status_of(v)).collect();
    let status = aggregate_status(&statuses)?;
    let run_id = runs.iter().filter_map(|r| r["id"].as_u64()).max();
    let id = run_id.or_else(|| checks.iter().filter_map(|c| c["id"].as_u64()).max())?;
    let failed_url = runs.iter().chain(checks.iter()).find(|v| status_of(v) == CiStatus::Failed).and_then(|v| v["html_url"].as_str());
    let own_url = runs.iter().chain(checks.iter()).find(|v| v["id"].as_u64() == Some(id)).and_then(|v| v["html_url"].as_str());
    let web_url = failed_url.or(own_url).map(str::to_owned).unwrap_or_else(|| format!("{}/{}/commit/{}/checks", web, repo, sha));
    let updated_at = runs.iter().filter_map(|r| r["updated_at"].as_str())
        .chain(checks.iter().filter_map(|c| c["completed_at"].as_str().or(c["started_at"].as_str())))
        .max().unwrap_or_default().to_string();
    Some(CheckRun { id, sha: Some(sha.into()), status, web_url, updated_at })
}

/// Workflow koşu listesi → commit başına toplu check koşuları (yeni→eski).
pub fn group_runs(runs: &[Value], web: &str, repo: &str) -> Vec<CheckRun> {
    let mut shas: Vec<&str> = Vec::new();
    for sha in runs.iter().filter_map(|r| r["head_sha"].as_str()) { if !shas.contains(&sha) { shas.push(sha); } }
    let mut list: Vec<CheckRun> = shas.into_iter().filter_map(|sha| aggregate(sha, runs, &[], web, repo)).collect();
    list.sort_by(|a, b| b.id.cmp(&a.id));
    list
}

/// Runner kesintisi gibi altyapı kaynaklı düşüş metinleri (job annotation'ı).
pub fn runner_failure_text(text: &str) -> bool {
    const MARKERS: [&str; 6] = [
        "received a shutdown signal",
        "lost communication with the server",
        "exceeded the maximum execution time",
        "hosted runner encountered an error",
        "runner has received a shutdown",
        "the operation was canceled by the runner",
    ];
    let text = text.to_lowercase();
    MARKERS.iter().any(|m| text.contains(m))
}

fn annotation_text(value: &Value) -> String {
    value.as_array().map(|list| list.iter()
        .map(|a| format!("{} {}", a["title"].as_str().unwrap_or_default(), a["message"].as_str().unwrap_or_default()).trim().to_string())
        .filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")).unwrap_or_default()
}

/// Düşen job'un kalıcı sebep adı. Runner kesintisi `runner_system_failure`, süre aşımı `job_execution_timeout`
/// (ikisi de altyapı); açıklaması okunmuş ve altyapı metni olmayan `failure` `script_failure`. Açıklama okunamadıysa
/// boş: akış log kuyruğuna bakar. Diğer sonuçlar (`startup_failure`, `action_required`) olduğu gibi kalır.
pub fn failure_detail(conclusion: &str, annotations: Option<&str>) -> String {
    if annotations.is_some_and(runner_failure_text) { return "runner_system_failure".into(); }
    match conclusion {
        "timed_out" => "job_execution_timeout".into(),
        "failure" => if annotations.is_some() { "script_failure".into() } else { String::new() },
        other => other.into(),
    }
}

fn failure_kind(detail: &str) -> FailureKind {
    if ci_failure_is_infra(detail) { FailureKind::Infra }
    else if detail.trim() == "script_failure" { FailureKind::Script }
    else { FailureKind::Unknown(detail.into()) }
}

/// GitHub'da `allow_failure` karşılığı yok (`continue-on-error` job'u başarılı görünür; zorunlu check listesi
/// yönetici yetkisi ister): her zaman false.
pub fn check_job_from(job: &Value, stage: &str, annotations: Option<&str>) -> CheckJob {
    let status = ci_status(job["status"].as_str(), job["conclusion"].as_str());
    let detail = if status == CiStatus::Failed { failure_detail(job["conclusion"].as_str().unwrap_or_default(), annotations) } else { String::new() };
    CheckJob {
        id: job["id"].as_u64().unwrap_or_default(),
        name: job["name"].as_str().map(str::to_owned),
        stage: stage.into(),
        allow_failure: false,
        web_url: job["html_url"].as_str().unwrap_or_default().into(),
        status,
        failure: failure_kind(&detail),
        failure_detail: detail,
    }
}

/// Actions log satırlarının başındaki ISO zaman damgası (ajana giden kuyruk kısalır).
fn strip_log_timestamps(text: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?m)^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z ").unwrap()).replace_all(text, "").into_owned()
}

/// Job yeniden koşturma yanıtı: 2xx başarı; 401 ya da "Resource not accessible" yetki reddi (kalan denemeleri keser);
/// hız sınırı belirsiz; diğer 4xx yalnız o job için kesin ret; 5xx belirsiz.
pub fn classify_retry_response(status: Option<u16>, body: &str) -> crate::rules::RetryResponse {
    use crate::rules::RetryResponse;
    let Some(status) = status else { return RetryResponse::Unknown };
    if (200..300).contains(&status) { return RetryResponse::Ok; }
    if body.to_lowercase().contains("rate limit") { return RetryResponse::Unknown; }
    if status == 401 || permission_denial_is_sticky(body) { RetryResponse::NoPermission }
    else if (400..500).contains(&status) { RetryResponse::Rejected }
    else { RetryResponse::Unknown }
}

/// GitHub belirtecin izni olmadığını açıkça söylüyor: oturum boyu hatırlanır.
pub fn permission_denial_is_sticky(body: &str) -> bool { body.contains("Resource not accessible by") }

// ── Test sunucusu ─────────────────────────────────────────────────────────

/// Yöntem, yol, sorgu, başlık ve gövdeyi kaydeden sahte HTTP sunucusu; yanıtı işleyici üretir.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    pub struct Req { pub method: String, pub path: String, pub query: String, pub headers: Vec<(String, String)>, pub body: String }
    impl Req {
        pub fn header(&self, name: &str) -> Option<&str> { self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()) }
        pub fn json(&self) -> serde_json::Value { serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null) }
    }
    pub struct Resp { pub status: u16, pub headers: Vec<(String, String)>, pub body: String }
    impl Resp {
        pub fn json(status: u16, body: serde_json::Value) -> Self { Self { status, headers: Vec::new(), body: body.to_string() } }
        pub fn text(status: u16, body: &str) -> Self { Self { status, headers: Vec::new(), body: body.into() } }
        pub fn with_header(mut self, name: &str, value: &str) -> Self { self.headers.push((name.into(), value.into())); self }
    }
    pub type Handler = Arc<dyn Fn(&Req, &str) -> Resp + Send + Sync>;

    pub struct FakeServer { pub base: String, pub requests: Arc<Mutex<Vec<Req>>>, task: tokio::task::JoinHandle<()> }
    impl Drop for FakeServer { fn drop(&mut self) { self.task.abort(); } }
    impl FakeServer {
        pub fn calls(&self) -> Vec<String> { self.requests.lock().unwrap().iter().map(|r| format!("{} {}", r.method, r.path)).collect() }
        pub fn find(&self, method: &str, path: &str) -> Option<Req> { self.requests.lock().unwrap().iter().find(|r| r.method == method && r.path == path).cloned() }
    }

    /// İşleyiciye istek ve sunucunun kök adresi (yönlendirme için) verilir.
    pub async fn serve(handler: Handler) -> FakeServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (recorded, root) = (requests.clone(), base.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let mut data = Vec::new();
                let mut buffer = [0; 4096];
                let header_end = loop {
                    if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") { break Some(at + 4); }
                    match stream.read(&mut buffer).await { Ok(0) | Err(_) => break None, Ok(n) => data.extend_from_slice(&buffer[..n]) }
                };
                let Some(header_end) = header_end else { continue };
                let head = String::from_utf8_lossy(&data[..header_end]).to_string();
                let mut lines = head.lines();
                let mut first = lines.next().unwrap_or_default().split_whitespace();
                let method = first.next().unwrap_or_default().to_string();
                let target = first.next().unwrap_or_default().to_string();
                let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect();
                let length: usize = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
                while data.len() < header_end + length {
                    match stream.read(&mut buffer).await { Ok(0) | Err(_) => break, Ok(n) => data.extend_from_slice(&buffer[..n]) }
                }
                let body = String::from_utf8_lossy(&data[header_end..(header_end + length).min(data.len())]).to_string();
                let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), q.to_string())).unwrap_or((target.clone(), String::new()));
                let request = Req { method, path, query, headers, body };
                recorded.lock().unwrap().push(request.clone());
                let response = handler(&request, &root);
                let extra: String = response.headers.iter().map(|(k, v)| format!("{}: {}\r\n", k, v)).collect();
                let text = format!("HTTP/1.1 {} test\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{}",
                    response.status, response.body.len(), extra, response.body);
                let _ = stream.write_all(text.as_bytes()).await;
            }
        });
        FakeServer { base, requests, task }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{serve, Req, Resp};
    use super::*;
    use crate::rules::{self, RetryResponse};
    use std::sync::Arc;

    fn fixture(text: &str) -> Value { serde_json::from_str(text).unwrap() }
    fn pulls() -> Value { fixture(include_str!("../tests/fixtures/github-pulls.json")) }
    fn runs() -> Value { fixture(include_str!("../tests/fixtures/github-workflow-runs.json")) }
    fn check_runs() -> Value { fixture(include_str!("../tests/fixtures/github-check-runs.json")) }
    fn jobs() -> Value { fixture(include_str!("../tests/fixtures/github-jobs.json")) }

    const HEAD: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    const OLD: &str = "0f9e8d7c6b5a49382716051f2e3d4c5b6a798011";

    fn client_for<'a>(client: &'a reqwest::Client, base: &str) -> GitHub<&'a reqwest::Client> {
        let mut gh = GitHub::with_endpoints(client, base.to_string(), "https://github.test".into(), "acme/shop", "ghp_fake".into());
        gh.retry_delay = Duration::from_millis(1);
        gh
    }

    fn change<'a>(reviewers: &'a [String], assignees: &'a [String]) -> NewChange<'a> {
        NewChange { source_branch: "feature/SHOP-7-sepet", target_branch: "main", title: "feat(sepet): indirim (SHOP-7)", description: "Açıklama",
            reviewer_ids: reviewers, assignee_ids: assignees, remove_source_branch: true, squash: true }
    }

    #[test]
    fn endpoints_cover_github_com_and_enterprise() {
        assert_eq!(endpoints(""), ("https://api.github.com".into(), "https://github.com".into()));
        assert_eq!(endpoints("https://github.com/"), ("https://api.github.com".into(), "https://github.com".into()));
        assert_eq!(endpoints("https://ghe.acme.test"), ("https://ghe.acme.test/api/v3".into(), "https://ghe.acme.test".into()));
        assert_eq!(endpoints("https://ghe.acme.test/api/v3/"), ("https://ghe.acme.test/api/v3".into(), "https://ghe.acme.test".into()));
        let mut config = Config::default();
        config.host.kind = HostKind::GitHub;
        config.host.url = "https://ghe.acme.test".into();
        config.host.repo = "acme/shop".into();
        let gh = GitHub::new(reqwest::Client::new(), &config, "t".into());
        assert_eq!(gh.repo_url("/pulls"), "https://ghe.acme.test/api/v3/repos/acme/shop/pulls");
        assert_eq!(gh.kind(), HostKind::GitHub);
        assert_eq!(gh.capabilities(), HostCapabilities { can_retry_single_job: true, can_create_pipeline: false });
    }

    #[test]
    fn mergeable_state_maps_to_domain_and_ui_words() {
        let list = pulls();
        let prs: Vec<ChangeRequest> = list.as_array().unwrap().iter().map(|p| change_request_from_pr(p, None)).collect();
        let summary: Vec<(u64, Mergeable, Option<&str>)> = prs.iter().map(|p| (p.number, p.mergeable.clone(), p.merge_detail.as_deref())).collect();
        assert_eq!(summary, vec![
            (41, Mergeable::Clean, Some("mergeable")),
            (42, Mergeable::Conflict, Some("conflict")),
            (43, Mergeable::Blocked("blocked".into()), Some("blocked")),
            (44, Mergeable::NeedsRebase, Some("need_rebase")),
            (45, Mergeable::Clean, Some("unstable")),
            (46, Mergeable::Checking, Some("checking")),
            (47, Mergeable::Checking, Some("checking")),
            (48, Mergeable::Blocked("not_open".into()), Some("not_open")),
            (49, Mergeable::Blocked("not_open".into()), Some("not_open")),
        ]);
        assert!(prs[1].has_conflicts && rules::change_conflicts(&prs[1]));
        assert!(rules::change_conflicts_at_head(&prs[1], prs[1].head_sha.as_deref().unwrap()));
        assert_eq!(prs[0].state, CrState::Open);
        assert_eq!(prs[0].state.label(), "opened");
        assert_eq!(prs[7].state, CrState::Merged);
        assert_eq!(prs[8].state, CrState::Closed);
        assert_eq!(prs[0].source_branch, "feature/SHOP-7-sepet");
        assert_eq!(prs[0].target_branch, "main");
        assert_eq!(prs[0].head_sha.as_deref(), Some(HEAD));
        assert_eq!(prs[0].diff_head_sha.as_deref(), Some(HEAD));
        assert_eq!(prs[2].description, "", "null gövde boş metin");
    }

    #[test]
    fn check_runs_aggregate_across_workflows_and_apps() {
        let runs = runs()["workflow_runs"].as_array().unwrap().clone();
        let checks = check_runs()["check_runs"].as_array().unwrap().clone();
        // Baş commit: CI düştü, Lint başarılı, dış uygulama sürüyor → düştü; kimlik en yeni workflow koşusu.
        let head = aggregate(HEAD, &runs, &checks, "https://github.test", "acme/shop").unwrap();
        assert_eq!(head.id, 9002);
        assert_eq!(head.status, CiStatus::Failed);
        assert_eq!(head.web_url, "https://github.test/acme/shop/actions/runs/9001");
        assert_eq!(head.sha.as_deref(), Some(HEAD));
        assert_eq!(head.updated_at, "2026-11-20T10:12:00Z");
        // Eski commit: hepsi başarılı ya da atlandı → başarılı.
        let old = aggregate(OLD, &runs, &[], "https://github.test", "acme/shop").unwrap();
        assert_eq!((old.id, old.status.clone()), (8001, CiStatus::Success));
        let grouped = group_runs(&runs, "https://github.test", "acme/shop");
        assert_eq!(grouped.iter().map(|c| c.id).collect::<Vec<_>>(), [9002, 8001]);
        assert_eq!(rules::pick_check(&grouped, HEAD).unwrap().id, 9002);
        // Workflow yoksa yalnız dış check run'lar: kimlik check run'ınki.
        let only_checks = aggregate(HEAD, &[], &checks, "https://github.test", "acme/shop").unwrap();
        assert_eq!((only_checks.id, only_checks.status), (7003, CiStatus::Running));
        assert!(aggregate("yok", &runs, &[], "w", "r").is_none());
    }

    #[test]
    fn aggregate_status_precedence() {
        use CiStatus::*;
        assert_eq!(aggregate_status(&[Success, Failed, Running]), Some(Failed));
        assert_eq!(aggregate_status(&[Success, Running, Pending]), Some(Running));
        assert_eq!(aggregate_status(&[Success, Pending]), Some(Pending));
        assert_eq!(aggregate_status(&[Success, Canceled]), Some(Canceled));
        assert_eq!(aggregate_status(&[Success, Skipped, Skipped]), Some(Success));
        assert_eq!(aggregate_status(&[]), None);
        assert_eq!(ci_status(Some("completed"), Some("neutral")), Skipped);
        assert_eq!(ci_status(Some("completed"), Some("startup_failure")), Failed);
        assert_eq!(ci_status(Some("completed"), Some("action_required")), Failed);
        assert_eq!(ci_status(Some("waiting"), None), Pending);
        assert_eq!(ci_status(Some("in_progress"), None), Running);
        assert_eq!(rules::check_status_class(&ci_status(Some("completed"), Some("stale"))), rules::PipelineClass::Pending);
    }

    #[test]
    fn jobs_become_failed_checks_with_infra_classification() {
        let list = jobs()["jobs"].as_array().unwrap().clone();
        let annotations = |id: u64| match id {
            5102 => Some("The self-hosted runner: build-3 lost communication with the server."),
            5101 => Some("Process completed with exit code 1."),
            _ => None,
        };
        let checks: Vec<CheckJob> = list.iter().map(|j| check_job_from(j, "CI", annotations(j["id"].as_u64().unwrap()))).collect();
        let (blocking, tolerated) = rules::select_failed_checks(&checks);
        assert!(tolerated.is_empty(), "allow_failure karşılığı yok");
        assert_eq!(blocking.iter().map(|c| c.id).collect::<Vec<_>>(), [5101, 5102, 5103, 5104]);
        assert_eq!(blocking[0].failure, FailureKind::Script);
        assert_eq!(blocking[1].failure, FailureKind::Infra);
        assert_eq!(blocking[1].failure_detail, "runner_system_failure");
        assert_eq!(blocking[2].failure, FailureKind::Infra, "timed_out");
        assert_eq!(blocking[3].failure, FailureKind::Unknown(String::new()), "açıklama okunamadı: log kuyruğuna bakılır");
        assert_eq!(blocking[0].stage, "CI");
        assert_eq!(blocking[0].web_url, "https://github.test/acme/shop/actions/runs/9001/job/5101");
        // Kalıcı kayıttan geri okunduğunda sınıflama aynı.
        for check in &blocking {
            let stored: crate::model::FailedJob = check.clone().into();
            assert_eq!(&FailedCheck::from(&stored), check);
        }
        assert!(!rules::ci_failures_all_infra(&blocking.iter().cloned().map(Into::into).collect::<Vec<_>>(), &[]));
        let infra_only: Vec<crate::model::FailedJob> = blocking[1..3].iter().cloned().map(Into::into).collect();
        assert!(rules::ci_failures_all_infra(&infra_only, &[]));
        assert_eq!(failure_detail("startup_failure", None), "startup_failure");
        assert!(runner_failure_text("The runner has received a shutdown signal. This can happen when..."));
    }

    #[test]
    fn retry_and_error_classification() {
        assert_eq!(classify_retry_response(Some(201), ""), RetryResponse::Ok);
        assert_eq!(classify_retry_response(Some(401), "{}"), RetryResponse::NoPermission);
        assert_eq!(classify_retry_response(Some(403), r#"{"message":"Resource not accessible by personal access token"}"#), RetryResponse::NoPermission);
        assert_eq!(classify_retry_response(Some(403), r#"{"message":"This job is not retryable"}"#), RetryResponse::Rejected);
        assert_eq!(classify_retry_response(Some(403), r#"{"message":"API rate limit exceeded"}"#), RetryResponse::Unknown);
        assert_eq!(classify_retry_response(Some(502), ""), RetryResponse::Unknown);
        assert_eq!(classify_retry_response(None, ""), RetryResponse::Unknown);
        use reqwest::StatusCode;
        for (status, body, limited, kind) in [
            (401, r#"{"message":"Bad credentials"}"#, false, HostErrorKind::PermissionDenied),
            (403, r#"{"message":"Resource not accessible by personal access token"}"#, false, HostErrorKind::PermissionDenied),
            (403, r#"{"message":"API rate limit exceeded for user"}"#, false, HostErrorKind::Transient),
            (403, r#"{"message":"Forbidden"}"#, true, HostErrorKind::Transient),
            (404, r#"{"message":"Not Found"}"#, false, HostErrorKind::NotFound),
            (422, r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest","field":"head","code":"invalid"}]}"#, false, HostErrorKind::Fatal),
            (429, "", false, HostErrorKind::Transient),
            (502, "<html>", false, HostErrorKind::Transient),
        ] {
            let error = api_error(StatusCode::from_u16(status).unwrap(), "/x", body, limited);
            assert_eq!(error.kind, kind, "{status} {body}");
            assert!(error.message.starts_with(&format!("GitHub HTTP {}", status)), "{}", error.message);
        }
        let invalid_head = api_error(StatusCode::UNPROCESSABLE_ENTITY, "/pulls", r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest","field":"head","code":"invalid"}]}"#, false);
        assert!(head_not_ready(&invalid_head.message));
        assert!(!head_not_ready(&api_error(StatusCode::UNPROCESSABLE_ENTITY, "/pulls", r#"{"message":"A pull request already exists"}"#, false).message));
    }

    #[test]
    fn reviewer_logins_are_validated_and_split() {
        assert!(valid_login("octo-cat") && valid_login("@octocat") && valid_login("a1"));
        assert!(!valid_login("") && !valid_login("-x") && !valid_login("x-") && !valid_login("a--b") && !valid_login("12 3") && !valid_login(&"a".repeat(40)));
        assert!(valid_reviewer("acme/core-team") && !valid_reviewer("acme/") && !valid_reviewer("acme/a b"));
        let ids = vec!["@octocat".to_string(), "acme/core".into(), " ".into()];
        assert_eq!(split_reviewers(&ids), (vec!["octocat".to_string()], vec!["core".to_string()]));
    }

    /// PR araması, açılış (gövde, başlıklar, inceleyen/atanan uçları) ve dal henüz tanınmadığında yeniden deneme.
    #[tokio::test]
    async fn finds_and_creates_pull_requests() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = attempts.clone();
        let api = serve(Arc::new(move |req: &Req, _: &str| {
            let pr = pulls()[0].clone();
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/repos/acme/shop/pulls") if req.query.contains("head=acme%3Afeature%2FSHOP-7-sepet") => Resp::json(200, json!([pr])),
                ("GET", "/repos/acme/shop/pulls") => Resp::json(200, json!([])),
                ("GET", "/repos/acme/shop/pulls/41") => Resp::json(200, pr),
                ("GET", "/repos/acme/shop/actions/runs") => Resp::json(200, runs()),
                ("GET", p) if p.starts_with("/repos/acme/shop/commits/") => Resp::json(200, check_runs()),
                ("POST", "/repos/acme/shop/pulls") => {
                    if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Resp::json(422, json!({"message":"Validation Failed","errors":[{"resource":"PullRequest","field":"head","code":"invalid"}]}))
                    } else { Resp::json(201, pr) }
                }
                ("POST", "/repos/acme/shop/pulls/41/requested_reviewers") | ("POST", "/repos/acme/shop/issues/41/assignees") => Resp::json(201, json!({})),
                _ => Resp::json(404, json!({"message":"Not Found"})),
            }
        })).await;
        let client = reqwest::Client::new();
        let gh = client_for(&client, &api.base);

        let found = gh.find_open_change("feature/SHOP-7-sepet").await.unwrap().unwrap();
        assert_eq!(found.number, 41);
        assert_eq!(found.head_status, Some(CiStatus::Failed));
        assert_eq!(found.head_check.as_ref().map(|c| c.id), Some(9002));
        assert!(gh.find_open_change("baska-dal").await.unwrap().is_none());

        let reviewers = vec!["octocat".to_string(), "@acme/core".into()];
        let assignees = vec!["bob-dev".to_string()];
        let created = gh.create_change(change(&reviewers, &assignees)).await.unwrap();
        assert_eq!((created.number, created.url.as_str()), (41, "https://github.test/acme/shop/pull/41"));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2, "422 head geçersiz bir kez yeniden denendi");

        let post = api.find("POST", "/repos/acme/shop/pulls").unwrap();
        assert_eq!(post.json(), json!({"title":"feat(sepet): indirim (SHOP-7)","head":"feature/SHOP-7-sepet","base":"main","body":"Açıklama","draft":false}));
        assert_eq!(post.header("authorization"), Some("Bearer ghp_fake"));
        assert_eq!(post.header("x-github-api-version"), Some(API_VERSION));
        assert_eq!(post.header("user-agent"), Some(USER_AGENT));
        assert_eq!(post.header("accept"), Some("application/vnd.github+json"));
        assert_eq!(api.find("POST", "/repos/acme/shop/pulls/41/requested_reviewers").unwrap().json(), json!({"reviewers":["octocat"],"team_reviewers":["core"]}));
        assert_eq!(api.find("POST", "/repos/acme/shop/issues/41/assignees").unwrap().json(), json!({"assignees":["bob-dev"]}));
    }

    #[tokio::test]
    async fn create_reports_validation_errors_and_updates_description() {
        let api = serve(Arc::new(|req: &Req, _: &str| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/repos/acme/shop/pulls") => Resp::json(422, json!({"message":"Validation Failed","errors":[{"message":"No commits between main and x"}]})),
            ("PATCH", "/repos/acme/shop/pulls/41") => Resp::json(200, pulls()[0].clone()),
            ("PATCH", "/repos/acme/shop/pulls/42") => Resp::json(403, json!({"message":"Resource not accessible by personal access token"})),
            _ => Resp::json(404, json!({"message":"Not Found"})),
        })).await;
        let client = reqwest::Client::new();
        let gh = client_for(&client, &api.base);
        let error = gh.create_change(change(&[], &[])).await.unwrap_err();
        assert_eq!(error.kind, HostErrorKind::Fatal);
        assert!(error.message.starts_with("Dal gönderildi, PR açılamadı: GitHub HTTP 422"), "{}", error.message);
        assert!(error.message.contains("No commits between"));
        assert_eq!(api.calls().iter().filter(|c| c.as_str() == "POST /repos/acme/shop/pulls").count(), 1, "head dışı 422 yeniden denenmez");
        gh.update_change_description(41, "Yeni metin").await.unwrap();
        assert_eq!(api.find("PATCH", "/repos/acme/shop/pulls/41").unwrap().json(), json!({"body":"Yeni metin"}));
        let denied = gh.update_change_description(42, "x").await.unwrap_err();
        assert_eq!(denied.kind, HostErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn checks_jobs_logs_and_reruns_through_api() {
        let api = serve(Arc::new(|req: &Req, root: &str| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/repos/acme/shop/pulls/41") => Resp::json(200, pulls()[0].clone()),
            ("GET", "/repos/acme/shop/actions/runs") => {
                let all = runs();
                if req.query.contains(&format!("head_sha={}", HEAD)) {
                    let only: Vec<Value> = all["workflow_runs"].as_array().unwrap().iter().filter(|r| r["head_sha"] == HEAD).cloned().collect();
                    Resp::json(200, json!({"total_count": only.len(), "workflow_runs": only}))
                } else { Resp::json(200, all) }
            }
            ("GET", "/repos/acme/shop/actions/runs/9002") => Resp::json(200, runs()["workflow_runs"][1].clone()),
            ("GET", "/repos/acme/shop/actions/runs/9001/jobs") => Resp::json(200, jobs()),
            ("GET", "/repos/acme/shop/actions/runs/9002/jobs") => Resp::json(200, json!({"total_count":1,"jobs":[{"id":5201,"run_id":9002,"name":"lint","status":"completed","conclusion":"success","html_url":"https://github.test/j/5201"}]})),
            ("GET", p) if p.starts_with("/repos/acme/shop/commits/") => Resp::json(200, check_runs()),
            ("GET", "/repos/acme/shop/check-runs/5101/annotations") => Resp::json(200, json!([{"title":"","message":"Process completed with exit code 1."}])),
            ("GET", "/repos/acme/shop/check-runs/5102/annotations") => Resp::json(200, json!([{"title":"","message":"The runner has received a shutdown signal."}])),
            ("GET", "/repos/acme/shop/check-runs/5103/annotations") => Resp::json(200, json!([])),
            ("GET", "/repos/acme/shop/actions/jobs/5101/logs") => Resp::text(302, "").with_header("Location", &format!("{}/blob/log-5101", root)),
            ("GET", "/blob/log-5101") => Resp::text(200, "2026-11-20T10:00:01.1234567Z ##[group]Run tests\n2026-11-20T10:00:02.0000000Z \u{1b}[31mFAIL\u{1b}[0m test_sepet\n"),
            ("GET", "/repos/acme/shop/actions/jobs/5102/logs") => Resp::json(410, json!({"message":"Gone"})),
            ("POST", "/repos/acme/shop/actions/jobs/5101/rerun") => Resp::text(201, ""),
            ("GET", "/repos/acme/shop/actions/jobs/5101") => Resp::json(200, jobs()["jobs"][1].clone()),
            ("POST", "/repos/acme/shop/actions/jobs/5102/rerun") => Resp::json(403, json!({"message":"Resource not accessible by personal access token"})),
            ("POST", "/repos/acme/shop/actions/jobs/5103/rerun") => Resp::json(403, json!({"message":"This job is not retryable"})),
            ("POST", "/repos/acme/shop/actions/runs/9001/rerun-failed-jobs") => Resp::text(201, ""),
            _ => Resp::json(404, json!({"message":"Not Found"})),
        })).await;
        let client = reqwest::Client::new();
        let gh = client_for(&client, &api.base);

        let list = gh.change_checks(41).await.unwrap();
        assert_eq!(list.iter().map(|c| (c.id, c.status.clone())).collect::<Vec<_>>(), [(9002, CiStatus::Failed), (8001, CiStatus::Success)]);
        // Önbellek yokken de kimlikten commit bulunur.
        let fresh = client_for(&client, &api.base);
        assert_eq!(fresh.check(9002).await.unwrap().unwrap().status, CiStatus::Failed);

        let checks = gh.check_jobs(9002).await.unwrap();
        let (blocking, _) = rules::select_failed_checks(&checks);
        assert_eq!(blocking.iter().map(|c| (c.id, c.failure.clone())).collect::<Vec<_>>(),
            [(5101, FailureKind::Script), (5102, FailureKind::Infra), (5103, FailureKind::Infra), (5104, FailureKind::Unknown(String::new()))]);
        assert!(checks.iter().any(|c| c.id == 7003 && c.stage == "buildkite" && c.status == CiStatus::Running), "Actions dışı check run job olarak görünür");
        assert!(!checks.iter().any(|c| c.id == 7001), "Actions check run'ı iki kez sayılmaz");

        let log = gh.job_log(5101, 1000).await.unwrap();
        assert_eq!(log, "##[group]Run tests\nFAIL test_sepet\n");
        let blob = api.find("GET", "/blob/log-5101").unwrap();
        assert_eq!(blob.header("user-agent"), Some(USER_AGENT));
        let gone = gh.job_log(5102, 1000).await.unwrap_err();
        assert!(gone.message.starts_with("Job logu alınamadı: GitHub HTTP 410"), "{}", gone.message);

        let retried = gh.retry_job(5101).await;
        assert_eq!(retried.attempt, JobRetry::Retried { old: 5101, new: 5101 }, "yeni deneme henüz yoksa eski kimlik");
        let denied = gh.retry_job(5102).await;
        assert!(matches!(denied.attempt, JobRetry::NoPermission { old: 5102, .. }) && denied.permission_sticky);
        let rejected = gh.retry_job(5103).await;
        assert!(matches!(rejected.attempt, JobRetry::Rejected { old: 5103, .. }));
        assert_eq!(rules::ci_retry_next(&[retried.attempt, rejected.attempt]), rules::RetryNext::Watch(vec![5101]));

        let rerun = gh.create_change_check(41).await.unwrap();
        assert_eq!((rerun.id, rerun.status), (9002, CiStatus::Pending));
        assert!(api.find("POST", "/repos/acme/shop/actions/runs/9001/rerun-failed-jobs").is_some());
        assert!(api.find("POST", "/repos/acme/shop/actions/runs/9002/rerun-failed-jobs").is_none(), "başarılı koşu yeniden koşmaz");
    }

    #[tokio::test]
    async fn rerun_without_failed_runs_or_permission_is_reported() {
        let api = serve(Arc::new(|req: &Req, _: &str| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/repos/acme/shop/pulls/41") => Resp::json(200, pulls()[0].clone()),
            ("GET", "/repos/acme/shop/pulls/45") => Resp::json(200, pulls()[4].clone()),
            ("GET", "/repos/acme/shop/actions/runs") if req.query.contains(&format!("head_sha={}", HEAD)) => Resp::json(200, runs()),
            ("GET", "/repos/acme/shop/actions/runs") => Resp::json(200, json!({"total_count":0,"workflow_runs":[]})),
            ("POST", "/repos/acme/shop/actions/runs/9001/rerun-failed-jobs") => Resp::json(403, json!({"message":"Resource not accessible by personal access token"})),
            _ => Resp::json(404, json!({"message":"Not Found"})),
        })).await;
        let client = reqwest::Client::new();
        let gh = client_for(&client, &api.base);
        match gh.create_change_check(41).await {
            Err(CheckCreateError::NoPermission { status, body }) => { assert_eq!(status, 403); assert!(body.contains("Resource not accessible")); }
            other => panic!("{:?}", other.map(|c| c.id)),
        }
        match gh.create_change_check(45).await {
            Err(CheckCreateError::Other(error)) => assert!(error.message.contains("yeni koşu açılamıyor"), "{}", error.message),
            other => panic!("{:?}", other.map(|c| c.id)),
        }
    }

    #[tokio::test]
    async fn links_users_and_merge_settings() {
        let api = serve(Arc::new(|req: &Req, _: &str| match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/repos/acme/shop/pulls") => Resp::json(200, pulls()),
            ("GET", p) if p.starts_with("/repos/acme/shop/pulls/") => {
                let number: u64 = p.rsplit('/').next().unwrap().parse().unwrap();
                Resp::json(200, pulls().as_array().unwrap().iter().find(|pr| pr["number"] == number).cloned().unwrap())
            }
            ("GET", "/repos/acme/shop/actions/runs") => Resp::json(200, runs()),
            ("GET", p) if p.starts_with("/repos/acme/shop/commits/") => Resp::json(403, json!({"message":"Resource not accessible by personal access token"})),
            ("GET", "/users/octocat") => Resp::json(200, json!({"login":"octocat","id":1})),
            ("GET", "/orgs/acme/teams/core") => Resp::json(200, json!({"name":"Core","slug":"core"})),
            ("GET", "/repos/acme/shop") => Resp::json(200, json!({"allow_squash_merge": false, "delete_branch_on_merge": true})),
            _ => Resp::json(404, json!({"message":"Not Found"})),
        })).await;
        let client = reqwest::Client::new();
        let gh = client_for(&client, &api.base);
        let links = gh.change_links_by_issue().await.unwrap();
        let shop7 = &links["SHOP-7"];
        assert_eq!((shop7.number, shop7.state.clone(), shop7.primary), (41, CrState::Open, true));
        assert_eq!(shop7.merge_detail.as_deref(), Some("mergeable"));
        assert_eq!(shop7.check_status, Some(CiStatus::Failed), "Checks okuma izni yoksa Actions yine okunur");
        assert_eq!(links["SHOP-12"].state, CrState::Merged);
        assert_eq!(links["SHOP-12"].number, 48);
        assert_eq!(gh.user_name("@octocat").await.unwrap(), "octocat");
        assert_eq!(gh.user_name("acme/core").await.unwrap(), "ekip Core");
        assert_eq!(gh.user_name("ghost").await.unwrap_err().kind, HostErrorKind::NotFound);
        assert!(gh.user_name("12 3").await.unwrap_err().message.contains("geçersiz"));
        let note = gh.merge_settings_note(true, true).await.unwrap();
        assert!(!note.ok && note.detail.contains("squash"), "{}", note.detail);
        assert!(gh.merge_settings_note(false, true).await.unwrap().ok);
    }
}
