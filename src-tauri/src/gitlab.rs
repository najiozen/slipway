//! GitLab API: MR oluşturma/güncelleme, pipeline ve job sorguları.

use crate::model::{Config, PipelineInfo, FailedJob};
use crate::domain::*;
use crate::providers::{BoxFuture, CodeHost, HostCapabilities, HostKind, NewChange};
use std::borrow::Borrow;
use crate::rules::{strip_ansi, tail_chars, RetryResponse};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Uygulamada istemciyi sahiplenir (`Arc<dyn CodeHost>`); testler ödünç istemciyle kurabilir.
pub struct GitLab<C = reqwest::Client> {
    pub client: C,
    pub base: String,
    pub token: String,
}

impl<C: Borrow<reqwest::Client>> GitLab<C> {
    pub fn new(client: C, config: &Config, token: String) -> Self {
        Self { client, base: format!("{}/api/v4/projects/{}", config.host.url, urlencoding::encode(&config.host.repo)), token }
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, HostError> {
        let response = self.client.borrow().get(format!("{}{}", self.base, path)).header("PRIVATE-TOKEN", &self.token)
            .query(query).send().await.map_err(|e| host_error(transport_error(&e)))?;
        let status = response.status();
        // Durum gövdeden önce: ara sunucunun HTML 502 sayfası da durum koduyla bildirilsin (geçici/yetki ayrımı buna bakar).
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&body).map(|v| v["message"].clone()).unwrap_or(Value::Null);
            return Err(host_error(format!("GitLab HTTP {} ({}): {}", status, path, message)));
        }
        response.json().await.map_err(|e| host_error(transport_error(&e)))
    }

    pub async fn find_open_mr(&self, branch: &str) -> Result<Option<ChangeRequest>, HostError> {
        let value = self.get("/merge_requests", &[("state", "opened".into()), ("source_branch", branch.into())]).await?;
        Ok(value.as_array().and_then(|list| list.first()).and_then(|mr| {
            mr["iid"].as_u64()?;
            mr["web_url"].as_str()?;
            Some(change_request_from_value(mr))
        }))
    }

    /// Push'tan hemen sonra GitLab dalı birkaç saniye geç tanıyabilir; "source_branch does not exist" için bekleyip tekrar dener.
    pub async fn create_mr(&self, change: &NewChange<'_>) -> Result<ChangeRequest, HostError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.create_mr_once(change).await {
                Err(error) if attempt < 8 && error.message.contains("does not exist") => {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                other => return other,
            }
        }
    }

    async fn create_mr_once(&self, change: &NewChange<'_>) -> Result<ChangeRequest, HostError> {
        let body = json!({
            "source_branch": change.source_branch, "target_branch": change.target_branch, "title": change.title, "description": change.description,
            "reviewer_ids": gitlab_user_ids(change.reviewer_ids)?, "assignee_ids": gitlab_user_ids(change.assignee_ids)?,
            "remove_source_branch": change.remove_source_branch, "squash": change.squash,
        });
        let response = self.client.borrow().post(format!("{}/merge_requests", self.base)).header("PRIVATE-TOKEN", &self.token)
            .json(&body).send().await.map_err(|e| host_error(e.to_string()))?;
        let code = response.status();
        let value: Value = response.json().await.map_err(|e| host_error(e.to_string()))?;
        if !code.is_success() { return Err(host_error(format!("Branch gönderildi, MR açılamadı: HTTP {} {}", code, value["message"]))); }
        value["web_url"].as_str().ok_or_else(|| host_error("MR URL yanıtı eksik.".into()))?;
        value["iid"].as_u64().ok_or_else(|| host_error("MR iid yanıtı eksik.".into()))?;
        Ok(change_request_from_value(&value))
    }

    pub async fn update_mr_description(&self, iid: u64, description: &str) -> Result<(), HostError> {
        let response = self.client.borrow().put(format!("{}/merge_requests/{}", self.base, iid)).header("PRIVATE-TOKEN", &self.token)
            .json(&json!({ "description": description })).send().await.map_err(|e| host_error(e.to_string()))?;
        if !response.status().is_success() { return Err(host_error(format!("MR açıklaması güncellenemedi: HTTP {}", response.status()))); }
        Ok(())
    }

    /// MR için yeni pipeline; bu uç noktanın yetki reddi ayrıca bildirilir.
    pub async fn create_mr_pipeline(&self, iid: u64) -> Result<CheckRun, CheckCreateError> {
        let response = self.client.borrow().post(format!("{}/merge_requests/{}/pipelines", self.base, iid)).header("PRIVATE-TOKEN", &self.token)
            .send().await.map_err(|e| CheckCreateError::Other(host_error(e.to_string())))?;
        let status = response.status();
        let body = response.text().await;
        if pipeline_create_denied(status.as_u16(), body.as_deref().unwrap_or_default()) {
            return Err(CheckCreateError::NoPermission { status: status.as_u16(), body: body.unwrap_or_default() });
        }
        let body = body.map_err(|e| CheckCreateError::Other(host_error(e.to_string())))?;
        let value: Value = serde_json::from_str(&body).map_err(|e| CheckCreateError::Other(host_error(e.to_string())))?;
        if !status.is_success() { return Err(CheckCreateError::Other(host_error(format!("Pipeline başlatılamadı: HTTP {} {}", status, value["message"])))); }
        check_from_value(&value).ok_or_else(|| CheckCreateError::Other(host_error("Pipeline kimliği dönmedi.".to_string())))
    }

    /// Tek job'u yeniden koşturur (`POST /jobs/:id/retry`); yanıt yeni job'dur. Bütün pipeline değil yalnız bu job koşar.
    /// `pipelines/:id/retry` düşen ve iptal edilen bütün job'ları (allow_failure dahil) koşturduğu için kullanılmaz.
    /// Yetki hatası ayrıca bildirilir; diğer 4xx kesin ret, bağlantı hatası ve 5xx belirsizdir (`Unknown`).
    pub async fn retry_job(&self, job_id: u64) -> RetryAttempt {
        let unknown = |error: String| RetryAttempt { attempt: JobRetry::Unknown { old: job_id, error }, permission_sticky: false };
        let response = match self.client.borrow().post(format!("{}/jobs/{}/retry", self.base, job_id)).header("PRIVATE-TOKEN", &self.token).send().await {
            Ok(response) => response,
            Err(error) => return unknown(error.to_string()),
        };
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let value: Option<Value> = serde_json::from_str(&body).ok();
        let message = value.as_ref().map(|v| v["message"].to_string()).unwrap_or_default();
        match classify_retry_response(Some(status.as_u16()), &body) {
            RetryResponse::NoPermission => return RetryAttempt { attempt: JobRetry::NoPermission { old: job_id, error: format!("HTTP {} {}", status, body) }, permission_sticky: permission_denial_is_sticky(&body) },
            RetryResponse::Rejected => return RetryAttempt { attempt: JobRetry::Rejected { old: job_id, error: format!("HTTP {} {}", status, message) }, permission_sticky: false },
            RetryResponse::Unknown => return unknown(format!("HTTP {} {}", status, message)),
            RetryResponse::Ok => {}
        }
        match value.as_ref().and_then(|v| v["id"].as_u64()) {
            Some(new) => RetryAttempt { attempt: JobRetry::Retried { old: job_id, new }, permission_sticky: false },
            None => unknown("yanıtta yeni job kimliği yok".into()),
        }
    }

    pub async fn mr(&self, iid: u64) -> Result<ChangeRequest, HostError> {
        Ok(change_request_from_value(&self.get(&format!("/merge_requests/{}", iid), &[]).await?))
    }

    pub async fn mr_pipelines(&self, iid: u64) -> Result<Vec<CheckRun>, HostError> {
        Ok(self.get(&format!("/merge_requests/{}/pipelines", iid), &[("per_page", "20".into())]).await?
            .as_array().map(|list| list.iter().filter_map(check_from_value).collect()).unwrap_or_default())
    }

    /// Bir dalın son pipeline'ları (yeni→eski); taban dalda da düşen testi ayırmak için.
    pub async fn branch_pipelines(&self, branch: &str) -> Result<Vec<CheckRun>, HostError> {
        Ok(self.get("/pipelines", &[("ref", branch.into()), ("per_page", "10".into()), ("order_by", "id".into()), ("sort", "desc".into())]).await?
            .as_array().map(|list| list.iter().filter_map(check_from_value).collect()).unwrap_or_default())
    }

    pub async fn pipeline(&self, id: u64) -> Result<Option<CheckRun>, HostError> {
        Ok(check_from_value(&self.get(&format!("/pipelines/{}", id), &[]).await?))
    }

    pub async fn pipeline_jobs(&self, id: u64) -> Result<Vec<CheckJob>, HostError> {
        Ok(self.get(&format!("/pipelines/{}/jobs", id), &[("per_page", "100".into()), ("include_retried", "false".into())]).await?
            .as_array().map(|list| list.iter().map(check_job_from_value).collect()).unwrap_or_default())
    }

    pub async fn job_trace(&self, job_id: u64, max_chars: usize) -> Result<String, HostError> {
        let response = self.client.borrow().get(format!("{}/jobs/{}/trace", self.base, job_id)).header("PRIVATE-TOKEN", &self.token)
            .send().await.map_err(|e| host_error(transport_error(&e)))?;
        if !response.status().is_success() { return Err(host_error(format!("Job logu alınamadı: HTTP {}", response.status()))); }
        let text = response.text().await.map_err(|e| host_error(transport_error(&e)))?;
        Ok(tail_chars(&strip_ansi(&text), max_chars))
    }

    /// Proje API kökünden sunucu kökü çıkarılır (`{gitlab_url}/api/v4/projects/...` → `{gitlab_url}`).
    fn server_root(&self) -> &str { self.base.split("/api/v4/").next().unwrap_or(&self.base) }

    pub async fn user(&self, id: &str) -> Result<String, HostError> {
        let id: u64 = id.trim().parse().map_err(|_| host_error(format!("GitLab kullanıcı kimliği sayı olmalı: {}", id)))?;
        let response = self.client.borrow().get(format!("{}/api/v4/users/{}", self.server_root(), id)).header("PRIVATE-TOKEN", &self.token)
            .send().await.map_err(|e| host_error(e.to_string()))?;
        let status = response.status();
        let value: Value = response.json().await.map_err(|e| host_error(e.to_string()))?;
        if !status.is_success() { return Err(host_error(format!("HTTP {}", status))); }
        Ok(value["username"].as_str().unwrap_or("?").to_string())
    }

    /// Son güncellenen 100 MR'dan iş kodu → MR bağlantısı. Başlık ve dal adında `ABC-123` aranır; açık MR öncelikli.
    /// Açık MR'lar için pipeline ve birleştirilebilirlik durumu ayrıca okunur.
    pub async fn mr_links_by_issue(&self) -> Result<HashMap<String, ChangeLink>, HostError> {
        let list = self.get("/merge_requests", &[("state", "all".into()), ("order_by", "updated_at".into()), ("per_page", "100".into())]).await?;
        let mut map: HashMap<String, ChangeLink> = HashMap::new();
        for mr in list.as_array().cloned().unwrap_or_default() {
            let title = mr["title"].as_str().unwrap_or_default();
            let branch = mr["source_branch"].as_str().unwrap_or_default();
            let base = ChangeLink {
                number: mr["iid"].as_u64().unwrap_or_default(),
                url: match mr["web_url"].as_str() { Some(u) => u.to_string(), None => continue },
                state: cr_state(mr["state"].as_str()),
                check_status: None, mergeable: None, merge_detail: None, primary: false,
            };
            let primary = primary_issue_ids(title, branch);
            for id in issue_ids_in(&format!("{} {}", title, branch)) {
                let link = ChangeLink { primary: primary.contains(&id), ..base.clone() };
                match map.get_mut(&id) {
                    None => { map.insert(id, link); }
                    // liste yeni→eski gelir: ilk görülen en güncel; açık MR her zaman öne geçer,
                    // kapanmışlar arasında işi teslim eden MR yalnız anan MR'ın önüne geçer
                    Some(entry) => if entry.state != CrState::Open && (link.state == CrState::Open || (!entry.primary && link.primary)) { *entry = link; },
                }
            }
        }
        let open_iids: Vec<u64> = { let mut v: Vec<u64> = map.values().filter(|l| l.state == CrState::Open).map(|l| l.number).collect(); v.sort(); v.dedup(); v };
        for iid in open_iids {
            if let Ok(detail) = self.mr(iid).await {
                let pipeline = detail.head_status;
                let merge_status = detail.merge_detail;
                let mergeable = detail.mergeable;
                for link in map.values_mut().filter(|l| l.number == iid) {
                    link.check_status = pipeline.clone();
                    link.mergeable = Some(mergeable.clone());
                    link.merge_detail = merge_status.clone();
                }
            }
        }
        Ok(map)
    }
}

impl<C: Borrow<reqwest::Client> + Send + Sync> CodeHost for GitLab<C> {
    fn kind(&self) -> HostKind { HostKind::GitLab }
    fn capabilities(&self) -> HostCapabilities { HostCapabilities { can_retry_single_job: true, can_create_pipeline: true } }
    fn find_open_change<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Option<ChangeRequest>, HostError>> { Box::pin(self.find_open_mr(branch)) }
    fn create_change<'a>(&'a self, change: NewChange<'a>) -> BoxFuture<'a, Result<ChangeRequest, HostError>> {
        Box::pin(async move { self.create_mr(&change).await })
    }
    fn update_change_description<'a>(&'a self, number: u64, description: &'a str) -> BoxFuture<'a, Result<(), HostError>> { Box::pin(self.update_mr_description(number, description)) }
    fn change(&self, number: u64) -> BoxFuture<'_, Result<ChangeRequest, HostError>> { Box::pin(self.mr(number)) }
    fn change_checks(&self, number: u64) -> BoxFuture<'_, Result<Vec<CheckRun>, HostError>> { Box::pin(self.mr_pipelines(number)) }
    fn branch_checks<'a>(&'a self, branch: &'a str) -> BoxFuture<'a, Result<Vec<CheckRun>, HostError>> { Box::pin(self.branch_pipelines(branch)) }
    fn check(&self, id: u64) -> BoxFuture<'_, Result<Option<CheckRun>, HostError>> { Box::pin(self.pipeline(id)) }
    fn check_jobs(&self, id: u64) -> BoxFuture<'_, Result<Vec<CheckJob>, HostError>> { Box::pin(self.pipeline_jobs(id)) }
    fn job_log(&self, job_id: u64, max_chars: usize) -> BoxFuture<'_, Result<String, HostError>> { Box::pin(self.job_trace(job_id, max_chars)) }
    fn retry_job(&self, job_id: u64) -> BoxFuture<'_, RetryAttempt> { Box::pin(GitLab::retry_job(self, job_id)) }
    fn create_change_check(&self, number: u64) -> BoxFuture<'_, Result<CheckRun, CheckCreateError>> { Box::pin(self.create_mr_pipeline(number)) }
    fn change_links_by_issue(&self) -> BoxFuture<'_, Result<HashMap<String, ChangeLink>, HostError>> { Box::pin(self.mr_links_by_issue()) }
    fn user_name<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String, HostError>> { Box::pin(self.user(id)) }
}

/// reqwest hatasının metni, alt nedenleriyle. Geçici türdeyse (`rules::transport_error_is_transient`) başına
/// `rules::TRANSIENT_READ_MARK` eklenir; okuma yolları bunu ardışık okuma hatası sayacına geçici olarak işler.
pub fn transport_error(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) { text.push_str(": "); text.push_str(&cause_text); }
        source = cause.source();
    }
    if crate::rules::transport_error_is_transient(error.is_timeout(), error.is_connect(), error.is_request(), error.is_body(), error.is_decode()) {
        format!("{}: {}", crate::rules::TRANSIENT_READ_MARK, text)
    } else { text }
}

/// MR'ın teslim ettiği işler: başlığın başındaki ya da sonundaki `(ABC-n)` kodu; başlıkta kod yoksa
/// dal adında tek kod varsa o. Başlık içinde anılan ya da çok kodlu dallardaki işler sayılmaz.
pub fn primary_issue_ids(title: &str, branch: &str) -> Vec<String> {
    static RE: std::sync::OnceLock<(regex::Regex, regex::Regex)> = std::sync::OnceLock::new();
    let (head, tail) = RE.get_or_init(|| (
        regex::Regex::new(r"^\s*([A-Z][A-Z0-9]*-\d+)\b").unwrap(),
        regex::Regex::new(r"\(([A-Z][A-Z0-9]*-\d+)\)\s*$").unwrap(),
    ));
    let mut ids: Vec<String> = [head, tail].iter().filter_map(|re| re.captures(title)).map(|c| c[1].to_string()).collect();
    ids.dedup();
    if ids.is_empty() && issue_ids_in(title).is_empty() {
        let in_branch = issue_ids_in(branch);
        if in_branch.len() == 1 { ids = in_branch; }
    }
    ids
}

/// Metindeki `ABC-123` biçimli iş kodları (dal adındaki `ABC-125-akan-...` da yakalanır).
pub fn issue_ids_in(text: &str) -> Vec<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\b([A-Z][A-Z0-9]*-\d+)\b").unwrap());
    let mut ids = Vec::new();
    for m in re.find_iter(text) {
        let id = m.as_str().to_string();
        if !ids.contains(&id) { ids.push(id); }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::{issue_ids_in, primary_issue_ids};

    #[test]
    fn finds_issue_ids_in_titles_and_branches() {
        assert_eq!(issue_ids_in("fix(checkout): x (ABC-561) feature/ABC-125-sepet-ozeti"), vec!["ABC-561", "ABC-125"]);
        assert!(issue_ids_in("fix/example-branch").is_empty());
    }

    #[test]
    fn primary_ids_come_from_title_head_or_tail() {
        assert_eq!(primary_issue_ids("fix(checkout): x (ABC-561)", "fix/ABC-561-plan"), vec!["ABC-561"]);
        assert_eq!(primary_issue_ids("ABC-574: Kampanya bandı", "feature/ABC-574-kampanya"), vec!["ABC-574"]);
        // başlıkta anılan iş teslim edilmiş sayılmaz
        assert_eq!(primary_issue_ids("Sepet: ilk ürün (ABC-125 devamı) (ABC-581)", "feature/ABC-581-x"), vec!["ABC-581"]);
        assert_eq!(primary_issue_ids("feat(shipping): x (ABC-545)", "feature/ABC-84-ABC-515-geri"), vec!["ABC-545"]);
        // başlıkta kod yok: tek kodlu dal geçerli, çok kodlu dal değil
        assert_eq!(primary_issue_ids("fix(account): x", "feature/ABC-90-y"), vec!["ABC-90"]);
        assert!(primary_issue_ids("feat: indirim motoru v2", "feature/ABC-363-ABC-397-x").is_empty());
    }
}

#[cfg(test)]
pub fn pipeline_status_class(status: &str) -> crate::rules::PipelineClass {
    crate::rules::check_status_class(&ci_status(status))
}

/// GitLab job `failure_reason` altyapı kaynaklı mı: runner, zamanlayıcı, GitLab API ya da süre sınırı. Bunlarda aynı
/// kodla yeniden koşu anlamlıdır. `script_failure` (test, lint, contract-drift) kod hatasıdır; yeniden koşu boştur.
/// `job_execution_timeout` da altyapı sayılır: eşzamanlı pipeline'lar runner'ı yavaşlatınca job süre sınırına
/// takılabilir, aynı commit'in sonraki pipeline'ı yeşil geçer. `missing_dependency_failure` ve `runner_unsupported`
/// yeniden koşuyla düzelmez, sayılmaz.
///
/// Yeni GitLab eski iki geniş değeri ayrıntılı değerlere böldü (`Enums::Ci::CommitStatus.failure_reason_aliases`):
/// `stuck_or_timeout_failure` yerine `stuck_pending_with_matching_runners`, `stuck_pending_no_matching_runners`,
/// `no_updates_running`, `no_updates_canceling`; `job_execution_timeout` yerine `server_timeout_running`,
/// `server_timeout_canceling`. Bunlar da altyapıdır: birden çok MR pipeline'ında onlarca job
/// runner bulamadan bekleyip `stuck_pending_no_matching_runners` ile düştü (hiç başlamadı, log boş).
/// Runner'ın kendi bildirdiği kesinti ve dış bağımlılık hataları (`runner_interrupted`,
/// `runner_external_dependency_failure`), gecikmeli job'un zamanlayıcıda kalması (`stale_schedule`) ve Job Router
/// hatası (`job_router_failure`) da GitLab'in "yeniden deneyin" dediği platform hatalarıdır.
/// Yapılandırma hataları (`runner_configuration_error`, `no_matching_runner`, `ci_quota_exceeded`, `user_blocked`,
/// `builds_disabled` ...) sayılmaz: yeniden koşu da Claude turu da onları düzeltmez.
pub fn ci_failure_is_infra(reason: &str) -> bool {
    matches!(reason.trim(), "runner_system_failure" | "stuck_or_timeout_failure" | "scheduler_failure" | "data_integrity_failure"
        | "api_failure" | "unknown_failure" | "job_execution_timeout"
        | "stuck_pending_no_matching_runners" | "stuck_pending_with_matching_runners" | "no_updates_running" | "no_updates_canceling"
        | "server_timeout_running" | "server_timeout_canceling" | "job_execution_server_timeout"
        | "runner_interrupted" | "runner_external_dependency_failure" | "stale_schedule" | "job_router_failure")
}

/// Job yeniden koşturma yanıtı. Önce HTTP durumu: 2xx her zaman başarıdır (gövdede geçen kelimeye bakılmaz). 401 ya da
/// kapsam işaretli gövde yetki reddidir ve kalan job denemelerini keser. İşaretsiz düz 403 (ör. "Job is not retryable")
/// yalnız o job için kesin ret sayılır; diğer job'lar denenmeye devam eder.
pub fn classify_retry_response(status: Option<u16>, body: &str) -> RetryResponse {
    let Some(status) = status else { return RetryResponse::Unknown };
    if (200..300).contains(&status) { return RetryResponse::Ok; }
    if status == 401 || permission_denial_is_sticky(body) { RetryResponse::NoPermission }
    else if (400..500).contains(&status) { RetryResponse::Rejected }
    else { RetryResponse::Unknown }
}

/// MR için yeni pipeline açma yanıtı yetki reddi mi: başarısız yanıtta 401/403 ya da kapsam işaretli gövde.
pub fn pipeline_create_denied(status: u16, body: &str) -> bool {
    !(200..300).contains(&status) && (matches!(status, 401 | 403) || permission_denial_is_sticky(body))
}

/// Yetki reddi oturum boyu hatırlansın mı: yalnız GitLab açıkça kapsam eksikliği bildirdiyse. İşaretsiz düz 401/403
/// o çağrı için yetki reddi sayılır ama sonraki job denemelerini kapatmaz.
pub fn permission_denial_is_sticky(body: &str) -> bool {
    body.contains("insufficient_scope") || body.contains("insufficient_granular_scope")
}

/// Aynı sınıflama eski hata metinlerini de okuyabildiği için state.json'dan sürdürme korunur.
/// Ayardaki kullanıcı kimlikleri (metin) GitLab API'sine sayı olarak gider.
fn gitlab_user_ids(ids: &[String]) -> Result<Vec<u64>, HostError> {
    ids.iter().map(|id| id.trim().parse::<u64>().map_err(|_| host_error(format!("GitLab kullanıcı kimliği sayı olmalı: {}", id)))).collect()
}

pub fn host_error(message: String) -> HostError {
    use crate::rules::{ci_read_kind, http_status_in, CiRead};
    let kind = if ci_read_kind(&message) == CiRead::Transient { HostErrorKind::Transient }
        else { match http_status_in(&message) {
            Some(401 | 403) => HostErrorKind::PermissionDenied,
            Some(404) => HostErrorKind::NotFound,
            _ => HostErrorKind::Fatal,
        }};
    HostError { kind, message }
}

pub fn cr_state(state: Option<&str>) -> CrState {
    match state.unwrap_or_default() {
        "opened" => CrState::Open, "locked" => CrState::Locked,
        "merged" => CrState::Merged, "closed" => CrState::Closed,
        other => CrState::Other(other.into()),
    }
}

impl CrState {
    pub fn label(&self) -> &str {
        match self { Self::Open => "opened", Self::Locked => "locked", Self::Merged => "merged",
            Self::Closed => "closed", Self::Other(s) => s }
    }
}

fn ci_status(status: &str) -> CiStatus {
    match status {
        "created" => CiStatus::Created, "waiting_for_resource" => CiStatus::WaitingForResource,
        "preparing" => CiStatus::Preparing, "pending" => CiStatus::Pending, "scheduled" => CiStatus::Scheduled,
        "running" => CiStatus::Running, "success" => CiStatus::Success, "failed" => CiStatus::Failed,
        "canceled" => CiStatus::Canceled, "canceling" => CiStatus::Canceling,
        "skipped" => CiStatus::Skipped, "manual" => CiStatus::Manual, other => CiStatus::Other(other.into()),
    }
}

impl CiStatus {
    pub fn label(&self) -> &str {
        match self {
            Self::Created => "created", Self::WaitingForResource => "waiting_for_resource", Self::Preparing => "preparing",
            Self::Pending => "pending", Self::Scheduled => "scheduled", Self::Running => "running", Self::Success => "success",
            Self::Failed => "failed", Self::Canceled => "canceled", Self::Canceling => "canceling", Self::Skipped => "skipped",
            Self::Manual => "manual", Self::Other(s) => s,
        }
    }
}

fn change_request_from_value(value: &Value) -> ChangeRequest {
    let detail = value["detailed_merge_status"].as_str();
    let mergeable = match detail.unwrap_or_default() {
        "mergeable" => Mergeable::Clean, "conflict" => Mergeable::Conflict, "need_rebase" => Mergeable::NeedsRebase,
        "checking" | "unchecked" | "preparing" | "approvals_syncing" => Mergeable::Checking,
        "" => Mergeable::Unknown, other => Mergeable::Blocked(other.into()),
    };
    ChangeRequest {
        number: value["iid"].as_u64().unwrap_or_default(),
        url: value["web_url"].as_str().unwrap_or_default().into(),
        state: cr_state(value["state"].as_str()),
        head_sha: value["sha"].as_str().map(str::to_owned),
        diff_head_sha: value["diff_refs"]["head_sha"].as_str().map(str::to_owned),
        source_branch: value["source_branch"].as_str().unwrap_or_default().into(),
        target_branch: value["target_branch"].as_str().unwrap_or_default().into(),
        title: value["title"].as_str().unwrap_or_default().into(),
        description: value["description"].as_str().unwrap_or_default().into(),
        mergeable, has_conflicts: value["has_conflicts"].as_bool().unwrap_or(false),
        head_check: check_from_value(&value["head_pipeline"]),
        head_status: value["head_pipeline"]["status"].as_str().map(ci_status),
        head_check_sha: value["head_pipeline"]["sha"].as_str().unwrap_or_default().into(),
        merge_detail: detail.map(str::to_owned),
    }
}

fn check_from_value(value: &Value) -> Option<CheckRun> {
    Some(CheckRun {
        id: value["id"].as_u64()?, sha: value["sha"].as_str().map(str::to_owned),
        status: ci_status(value["status"].as_str().unwrap_or_default()),
        web_url: value["web_url"].as_str().unwrap_or_default().into(),
        updated_at: value["updated_at"].as_str().unwrap_or_default().into(),
    })
}

fn failure_kind(reason: &str) -> FailureKind {
    if ci_failure_is_infra(reason) { FailureKind::Infra }
    else if reason.trim() == "script_failure" { FailureKind::Script }
    else { FailureKind::Unknown(reason.into()) }
}

fn check_job_from_value(value: &Value) -> CheckJob {
    let reason = value["failure_reason"].as_str().unwrap_or_default();
    CheckJob {
        id: value["id"].as_u64().unwrap_or_default(),
        name: value["name"].as_str().map(str::to_owned),
        stage: value["stage"].as_str().unwrap_or_default().into(),
        allow_failure: value["allow_failure"].as_bool().unwrap_or(false),
        web_url: value["web_url"].as_str().unwrap_or_default().into(),
        status: ci_status(value["status"].as_str().unwrap_or_default()),
        failure: failure_kind(reason), failure_detail: reason.into(),
    }
}

// Kalıcı şema sınırı: alan adları, varsayılanlar ve tanınmayan metinler aynen korunur.
impl From<CheckRun> for PipelineInfo {
    fn from(check: CheckRun) -> Self {
        Self { id: check.id, sha: check.sha.unwrap_or_default(), status: check.status.label().into(), web_url: check.web_url,
            updated_at: check.updated_at, failed_jobs: Vec::new() }
    }
}
impl From<FailedCheck> for FailedJob {
    fn from(check: FailedCheck) -> Self {
        Self { id: check.id, name: check.name, stage: check.stage, allow_failure: check.allow_failure,
            web_url: check.web_url, failure_reason: check.failure_detail }
    }
}
impl From<&FailedJob> for FailedCheck {
    fn from(job: &FailedJob) -> Self {
        Self { id: job.id, name: job.name.clone(), stage: job.stage.clone(), allow_failure: job.allow_failure,
            web_url: job.web_url.clone(), failure: failure_kind(&job.failure_reason), failure_detail: job.failure_reason.clone() }
    }
}

/// Değiştirilmeden tutulan karakterizasyon testlerinin eski JSON girişleri.
/// Üretim API'sinde bu uyarlayıcılar bulunmaz; kararlar tipli rules fonksiyonlarına gider.
#[cfg(test)]
pub mod test_adapter {
    use super::*;
    use crate::rules;
    pub fn pipeline_from_value(v: &Value) -> Option<PipelineInfo> { check_from_value(v).map(Into::into) }
    pub fn pick_pipeline(list: &[Value], sha: &str) -> Option<PipelineInfo> {
        let checks: Vec<_> = list.iter().filter_map(check_from_value).collect();
        rules::pick_check(&checks, sha).map(Into::into)
    }
    pub fn select_failed_jobs(jobs: &[Value]) -> (Vec<FailedJob>, Vec<FailedJob>) {
        let (blocking, tolerated) = rules::select_failed_checks(&jobs.iter().map(check_job_from_value).collect::<Vec<_>>());
        (blocking.into_iter().map(Into::into).collect(), tolerated.into_iter().map(Into::into).collect())
    }
    pub fn mr_conflicts_at_head(v: &Value, sha: &str) -> bool { rules::change_conflicts_at_head(&change_request_from_value(v), sha) }
    pub fn mr_conflicts(v: &Value) -> bool { rules::change_conflicts(&change_request_from_value(v)) }
    pub fn base_merge_needed(enabled: bool, v: Option<&Value>, local: Option<bool>) -> bool {
        rules::change_base_merge_needed(enabled, v.map(change_request_from_value).as_ref(), local)
    }
    pub fn latest_finished_pipeline(list: &[Value]) -> Option<PipelineInfo> {
        rules::latest_finished_check(&list.iter().filter_map(check_from_value).collect::<Vec<_>>()).map(Into::into)
    }
    pub fn base_recovered(waited: &[String], broken: u64, latest: u64, jobs: &[Value]) -> bool {
        rules::base_checks_recovered(waited, broken, latest, &jobs.iter().map(check_job_from_value).collect::<Vec<_>>())
    }
    pub fn ci_retry_not_settled(jobs: &[Value], watch: Option<&rules::RetryWatch>, empty: bool) -> bool {
        rules::retry_checks_not_settled(&jobs.iter().map(check_job_from_value).collect::<Vec<_>>(), watch, empty)
    }
}

#[cfg(test)]
mod typed_mapping_tests {
    use super::*;
    use crate::rules;

    fn fixture(text: &str) -> Value { serde_json::from_str(text).unwrap() }
    fn pipelines() -> Value { fixture(include_str!("../tests/fixtures/gitlab-pipelines.json")) }
    fn requests() -> Value { fixture(include_str!("../tests/fixtures/gitlab-merge-requests.json")) }
    fn jobs() -> Value { fixture(include_str!("../tests/fixtures/gitlab-pipeline-jobs.json")) }

    #[test]
    fn fixture_checks_are_typed_and_keep_persisted_pipeline_schema() {
        let raw = pipelines();
        let checks: Vec<_> = raw.as_array().unwrap().iter().filter_map(check_from_value).collect();
        assert_eq!(checks.iter().map(|c| c.id).collect::<Vec<_>>(), [410, 415, 412, 409]);
        assert_eq!(checks[0].status, CiStatus::Failed);
        assert_eq!(checks[1].status, CiStatus::Running);
        assert_eq!(rules::pick_check(&checks, checks[0].sha.as_deref().unwrap()).unwrap().id, 412);
        assert_eq!(rules::latest_finished_check(&checks).unwrap().id, 412);
        assert!(rules::pick_check(&checks, "different-head").is_none());
        for check in checks {
            let original = raw.as_array().unwrap().iter().find(|v| v["id"].as_u64() == Some(check.id)).unwrap();
            let persisted: PipelineInfo = check.into();
            let mut expected = original.clone();
            expected.as_object_mut().unwrap().retain(|key, _| ["id", "sha", "status", "web_url", "updated_at"].contains(&key.as_str()));
            expected["failed_jobs"] = json!([]);
            assert_eq!(json!(persisted), expected);
        }
    }

    #[test]
    fn fixture_jobs_classify_failures_and_round_trip_old_state_fields() {
        let raw = jobs();
        let checks: Vec<_> = raw.as_array().unwrap().iter().map(check_job_from_value).collect();
        let (blocking, tolerated) = rules::select_failed_checks(&checks);
        assert_eq!(blocking.iter().map(|c| c.id).collect::<Vec<_>>(), [501, 502, 506, 508]);
        assert_eq!(blocking[0].failure, FailureKind::Script);
        assert_eq!(blocking[1].failure, FailureKind::Infra);
        assert_eq!(blocking[2].failure, FailureKind::Unknown(String::new()));
        assert_eq!(tolerated.iter().map(|c| c.id).collect::<Vec<_>>(), [503]);
        for job in blocking.into_iter().chain(tolerated) {
            let original = raw.as_array().unwrap().iter().find(|v| v["id"].as_u64() == Some(job.id)).unwrap();
            let mut expected = original.clone();
            // GitLab null verir; kalıcı eski şemada eksik sebep boş metindir.
            if expected["failure_reason"].is_null() { expected["failure_reason"] = json!(""); }
            let expected: FailedJob = serde_json::from_value(expected).unwrap();
            let actual: FailedJob = job.clone().into();
            assert_eq!(json!(actual), json!(expected));
            assert_eq!(FailedCheck::from(&actual), job);
        }
    }

    #[test]
    fn fixture_requests_preserve_states_heads_and_conflict_certainty() {
        let raw = requests();
        let requests: Vec<_> = raw.as_array().unwrap().iter().map(change_request_from_value).collect();
        assert_eq!(requests.len(), 10);
        assert_eq!(requests[0].state, CrState::Open);
        assert_eq!(requests[0].mergeable, Mergeable::Clean);
        assert_eq!(requests[1].mergeable, Mergeable::Conflict);
        assert_eq!(requests[2].mergeable, Mergeable::Checking);
        assert!(requests[2].has_conflicts);
        assert!(rules::change_conflicts(&requests[2]));
        assert!(!rules::change_conflicts_at_head(&requests[2], requests[2].head_sha.as_deref().unwrap()));
        assert_eq!(requests[3].state, CrState::Merged);
        assert_eq!(requests[4].state, CrState::Closed);
        assert!(!rules::change_conflicts(&requests[3]));
        assert_ne!(requests[0].head_sha, requests[5].head_sha);
        assert_eq!(requests[7].head_status, Some(CiStatus::Skipped));
        assert_eq!(requests[8].head_status, Some(CiStatus::Manual));
        assert!(requests[9].head_check.is_none());
        for (request, original) in requests.iter().zip(raw.as_array().unwrap()) {
            assert_eq!(request.number, original["iid"].as_u64().unwrap());
            assert_eq!(request.url, original["web_url"].as_str().unwrap());
            assert_eq!(request.source_branch, original["source_branch"].as_str().unwrap());
            assert_eq!(request.target_branch, "main");
            assert_eq!(request.title, original["title"].as_str().unwrap());
            assert_eq!(request.description, "");
        }
    }

    #[test]
    fn partial_head_summary_keeps_status_without_inventing_a_pipeline() {
        let mut raw = requests()[0].clone();
        raw["head_pipeline"] = json!({"status":"success", "sha":"summary-head"});
        raw["diff_refs"] = json!({"head_sha":"diff-head"});
        raw["description"] = json!("Existing request description");
        let request = change_request_from_value(&raw);
        assert!(request.head_check.is_none());
        assert_eq!(request.head_status, Some(CiStatus::Success));
        assert_eq!(request.head_check_sha, "summary-head");
        assert_eq!(request.diff_head_sha.as_deref(), Some("diff-head"));
        assert_eq!(request.description, "Existing request description");
        assert!(!rules::change_base_merge_needed(true, Some(&request), Some(false)));
    }

    #[test]
    fn malformed_fixture_fields_keep_previous_defaults() {
        let mut raw = pipelines()[0].clone();
        raw["id"] = json!("410");
        assert!(check_from_value(&raw).is_none());
        raw["id"] = json!(410);
        raw["status"] = json!(false);
        raw["sha"] = Value::Null;
        raw["web_url"] = json!([]);
        let check = check_from_value(&raw).unwrap();
        assert_eq!(check.status, CiStatus::Other(String::new()));
        assert!(check.sha.is_none());
        assert_eq!(check.web_url, "");
        assert!(rules::pick_check(&[check], "").is_none());
        raw["sha"] = json!("");
        assert_eq!(rules::pick_check(&[check_from_value(&raw).unwrap()], "").unwrap().id, 410);
        let missing_name = check_job_from_value(&json!({"status":"success"}));
        assert!(!rules::base_checks_recovered(&[String::new()], 1, 2, &[missing_name]));
        let empty_name = check_job_from_value(&json!({"name":"", "status":"success"}));
        assert!(rules::base_checks_recovered(&[String::new()], 1, 2, &[empty_name]));
        let job = check_job_from_value(&json!({"status":"failed", "id":"501", "allow_failure":"true", "failure_reason":[]}));
        assert_eq!(job.id, 0);
        assert!(!job.allow_failure);
        assert_eq!(job.failure, FailureKind::Unknown(String::new()));
        let empty = change_request_from_value(&Value::Null);
        assert_eq!(empty.state, CrState::Other(String::new()));
        assert_eq!(empty.mergeable, Mergeable::Unknown);
        assert!(empty.head_sha.is_none());
    }

    #[test]
    fn future_values_and_locked_requests_remain_lossless() {
        let mut raw = requests()[0].clone();
        raw["state"] = json!("future-state");
        raw["detailed_merge_status"] = json!("future-merge-status");
        raw["head_pipeline"]["status"] = json!("future-check-status");
        let request = change_request_from_value(&raw);
        assert_eq!(request.state, CrState::Other("future-state".into()));
        assert_eq!(request.mergeable, Mergeable::Blocked("future-merge-status".into()));
        assert_eq!(request.merge_detail.as_deref(), Some("future-merge-status"));
        assert_eq!(request.state.label(), "future-state");
        let stored: PipelineInfo = request.head_check.unwrap().into();
        assert_eq!(stored.status, "future-check-status");
        raw["state"] = json!("locked");
        let request = change_request_from_value(&raw);
        assert_eq!(request.state, CrState::Locked);
        assert_eq!(rules::MrState::from_change(&request.state), rules::MrState::Open);
        assert!(!rules::change_conflicts(&request));
    }

    #[test]
    fn failure_reason_fixture_maps_to_domain_without_losing_details() {
        let table = fixture(include_str!("../tests/fixtures/ci-failure-reasons.json"));
        for case in table.as_array().unwrap() {
            let reason = case["reason"].as_str().unwrap();
            let kind = failure_kind(reason);
            assert_eq!(kind == FailureKind::Infra, case["infra"].as_bool().unwrap(), "{reason:?}");
            let old = FailedJob { failure_reason: reason.into(), ..FailedJob::default() };
            let check = FailedCheck::from(&old);
            assert_eq!(check.failure, kind);
            assert_eq!(FailedJob::from(check).failure_reason, reason);
        }
    }

    #[test]
    fn all_check_statuses_round_trip_and_unknown_remains_pending() {
        for (label, class) in [
            ("created", rules::PipelineClass::Pending), ("waiting_for_resource", rules::PipelineClass::Pending),
            ("preparing", rules::PipelineClass::Pending), ("pending", rules::PipelineClass::Pending),
            ("scheduled", rules::PipelineClass::Pending), ("running", rules::PipelineClass::Running),
            ("success", rules::PipelineClass::Success), ("failed", rules::PipelineClass::Failed),
            ("canceled", rules::PipelineClass::Canceled), ("canceling", rules::PipelineClass::Canceled),
            ("skipped", rules::PipelineClass::Skipped), ("manual", rules::PipelineClass::Manual),
            ("future-status", rules::PipelineClass::Pending), ("", rules::PipelineClass::Pending),
        ] {
            let mut raw = pipelines()[0].clone();
            raw["status"] = json!(label);
            let check = check_from_value(&raw).unwrap();
            assert_eq!(rules::check_status_class(&check.status), class);
            assert_eq!(PipelineInfo::from(check).status, label);
        }
    }

    #[test]
    fn host_error_kinds_match_existing_read_classification() {
        for (message, kind) in [
            ("GitLab HTTP 401 Unauthorized (/x): null", HostErrorKind::PermissionDenied),
            ("GitLab HTTP 403 Forbidden (/x): null", HostErrorKind::PermissionDenied),
            ("GitLab HTTP 404 Not Found (/x): null", HostErrorKind::NotFound),
            ("GitLab HTTP 400 Bad Request (/x): null", HostErrorKind::Fatal),
            ("GitLab HTTP 429 Too Many Requests (/x): null", HostErrorKind::Transient),
            ("GitLab HTTP 408 Request Timeout (/x): null", HostErrorKind::Transient),
            ("GitLab HTTP 502 Bad Gateway (/x): null", HostErrorKind::Transient),
            ("error decoding response body", HostErrorKind::Transient),
            ("geçici okuma hatası: HTTP 404 in response body", HostErrorKind::Transient),
        ] {
            let error = host_error(message.into());
            assert_eq!(error.kind, kind, "{message}");
            assert_eq!(error.to_string(), message);
        }
    }
}
