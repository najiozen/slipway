//! YouTrack HTTP sözleşmesi ve sağlayıcı JSON'unun iş modeline dönüşümü.

use crate::domain::{
    IssueComment, IssueKind, StateCategory, TrackerError, TrackerErrorKind, WorkItem,
};
use crate::model::CheckResult;
use crate::providers::{BoxFuture, IssueTracker, TrackerKind};
use serde_json::{json, Value};
use std::borrow::Borrow;

const ISSUE_FIELDS: &str = "idReadable,summary,description,project(shortName),customFields(name,value(name)),updated,comments(text,created,deleted,author(login)),links(direction,linkType(name,sourceToTarget,targetToSource),issues(idReadable,resolved))";
const STATE_FIELDS: &str = "idReadable,customFields(name,value(name))";

/// Uygulamada istemciyi sahiplenir (`Arc<dyn IssueTracker>`); testler ödünç istemciyle kurabilir.
pub struct YouTrack<C = reqwest::Client> {
    client: C,
    url: String,
    token: String,
    /// Bana atanmış işleri getiren sorgu (`tracker.query`).
    query: String,
}


impl<C: Borrow<reqwest::Client>> YouTrack<C> {
    pub fn new(client: C, url: &str, token: String) -> Self {
        Self {
            client,
            url: url.to_owned(),
            token,
            query: "for: me".into(),
        }
    }

    /// Atanan işler sorgusunu ayardan alır; boşsa varsayılan `for: me` kalır.
    pub fn with_query(mut self, query: &str) -> Self {
        if !query.trim().is_empty() { self.query = query.trim().to_owned(); }
        self
    }

    /// Mevcut sorgu, sıralama ve 500 kayıt sınırı aynen korunur; kapalı işleri de döndürebilir.
    pub async fn assigned_open(&self) -> Result<Vec<WorkItem>, TrackerError> {
        let mut output = Vec::new();
        for offset in (0..500).step_by(100) {
            let response = self
                .client
                .borrow()
                .get(format!("{}/api/issues", self.url))
                .bearer_auth(&self.token)
                .query(&[
                    ("query", self.query.as_str()),
                    ("fields", ISSUE_FIELDS),
                    ("$top", "100"),
                    ("$skip", &offset.to_string()),
                ])
                .send()
                .await
                .map_err(transport_error)?;
            if !response.status().is_success() {
                return Err(http_error(
                    response.status(),
                    format!("YouTrack HTTP {}", response.status()),
                ));
            }
            let page: Vec<Value> = response.json().await.map_err(transport_error)?;
            let count = page.len();
            output.extend(
                page.iter()
                    .filter_map(|item| work_item_from_value(item, &self.url)),
            );
            if count < 100 {
                break;
            }
        }
        Ok(output)
    }

    pub async fn get(&self, id: &str) -> Result<WorkItem, TrackerError> {
        let response = self
            .client
            .borrow()
            .get(format!("{}/api/issues/{}", self.url, id))
            .bearer_auth(&self.token)
            .query(&[("fields", ISSUE_FIELDS)])
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(http_error(
                response.status(),
                format!("YouTrack HTTP {}", response.status()),
            ));
        }
        let item: Value = response.json().await.map_err(transport_error)?;
        work_item_from_value(&item, &self.url).ok_or_else(|| TrackerError {
            kind: TrackerErrorKind::Fatal,
            message: "YouTrack yanıtında geçersiz iş kimliği.".into(),
        })
    }

    pub async fn set_state(&self, id: &str, state: &str) -> Result<(), TrackerError> {
        let body = json!({ "customFields": [{ "name": "State", "$type": "StateIssueCustomField", "value": { "name": state } }] });
        let response = self
            .client
            .borrow()
            .post(format!("{}/api/issues/{}", self.url, id))
            .bearer_auth(&self.token)
            .query(&[("fields", STATE_FIELDS)])
            .json(&body)
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(http_error(
                status,
                format!(
                    "HTTP {} {}",
                    status,
                    text.chars().take(200).collect::<String>()
                ),
            ));
        }
        Ok(())
    }

    pub async fn comment(&self, id: &str, markdown: &str) -> Result<(), TrackerError> {
        let response = self
            .client
            .borrow()
            .post(format!("{}/api/issues/{}/comments", self.url, id))
            .bearer_auth(&self.token)
            .query(&[("fields", "id")])
            .json(&json!({ "text": markdown }))
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(http_error(
                response.status(),
                format!("HTTP {}", response.status()),
            ));
        }
        Ok(())
    }

    pub async fn probe(&self) -> Vec<CheckResult> {
        let mut checks = Vec::new();
        let mut first_issue: Option<String> = None;
        let response = self
            .client
            .borrow()
            .get(format!("{}/api/issues", self.url))
            .bearer_auth(&self.token)
            .query(&[
                ("query", self.query.as_str()),
                ("fields", "idReadable"),
                ("$top", "1"),
            ])
            .send()
            .await;
        checks.push(match response {
            Ok(value) => {
                let ok = value.status().is_success();
                let status = value.status();
                if ok {
                    if let Ok(list) = value.json::<Vec<Value>>().await {
                        first_issue = list
                            .first()
                            .and_then(|i| i["idReadable"].as_str())
                            .map(str::to_string);
                    }
                }
                CheckResult {
                    name: "YouTrack API".into(),
                    ok,
                    detail: format!("HTTP {}", status),
                }
            }
            Err(error) => CheckResult {
                name: "YouTrack API".into(),
                ok: false,
                detail: error.to_string(),
            },
        });
        if let Some(id) = &first_issue {
            let response = self
                .client
                .borrow()
                .get(format!("{}/api/issues/{}", self.url, id))
                .bearer_auth(&self.token)
                .query(&[("fields", STATE_FIELDS)])
                .send()
                .await;
            checks.push(match response {
                Ok(value) if value.status().is_success() => {
                    let body: Value = value.json().await.unwrap_or_default();
                    let has_state = body["customFields"]
                        .as_array()
                        .map(|f| f.iter().any(|c| c["name"] == "State"))
                        .unwrap_or(false);
                    CheckResult {
                        name: "YouTrack alanları".into(),
                        ok: has_state,
                        detail: if has_state {
                            format!("{} · State alanı okunuyor", id)
                        } else {
                            "State alanı görünmüyor".into()
                        },
                    }
                }
                Ok(value) => CheckResult {
                    name: "YouTrack alanları".into(),
                    ok: false,
                    detail: format!("HTTP {}", value.status()),
                },
                Err(error) => CheckResult {
                    name: "YouTrack alanları".into(),
                    ok: false,
                    detail: error.to_string(),
                },
            });
        }
        checks
    }
}

impl<C: Borrow<reqwest::Client> + Send + Sync> IssueTracker for YouTrack<C> {
    fn kind(&self) -> TrackerKind {
        TrackerKind::YouTrack
    }
    fn assigned_open(&self) -> BoxFuture<'_, Result<Vec<WorkItem>, TrackerError>> {
        Box::pin(YouTrack::assigned_open(self))
    }
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<WorkItem, TrackerError>> {
        Box::pin(YouTrack::get(self, id))
    }
    fn set_state<'a>(&'a self, id: &'a str, state: &'a str) -> BoxFuture<'a, Result<(), TrackerError>> {
        Box::pin(YouTrack::set_state(self, id, state))
    }
    fn comment<'a>(&'a self, id: &'a str, markdown: &'a str) -> BoxFuture<'a, Result<(), TrackerError>> {
        Box::pin(YouTrack::comment(self, id, markdown))
    }
    fn probe(&self) -> BoxFuture<'_, Vec<CheckResult>> {
        Box::pin(YouTrack::probe(self))
    }
    fn issue_url(&self, id: &str) -> String {
        format!("{}/issue/{}", self.url, id)
    }
    fn valid_issue_id(&self, id: &str) -> bool {
        valid_issue_id(id)
    }
}

fn http_error(status: reqwest::StatusCode, message: String) -> TrackerError {
    let kind = match status.as_u16() {
        401 | 403 => TrackerErrorKind::PermissionDenied,
        404 => TrackerErrorKind::NotFound,
        408 | 429 | 500..=599 => TrackerErrorKind::Transient,
        _ => TrackerErrorKind::Fatal,
    };
    TrackerError { kind, message }
}

fn transport_error(error: reqwest::Error) -> TrackerError {
    let kind = if error.is_timeout() || error.is_connect() || error.is_body() {
        TrackerErrorKind::Transient
    } else {
        TrackerErrorKind::Fatal
    };
    TrackerError {
        kind,
        message: error.to_string(),
    }
}

pub(crate) fn work_item_from_value(item: &Value, url: &str) -> Option<WorkItem> {
    let id = item["idReadable"].as_str().unwrap_or_default();
    if !valid_issue_id(id) {
        return None;
    }
    let kind = match field(item, "Type").as_str() {
        "Bug" => IssueKind::Bug,
        "Feature" => IssueKind::Feature,
        "Task" => IssueKind::Task,
        other => IssueKind::Other(other.to_owned()),
    };
    let state = field(item, "State");
    // Yalnız sınıflandırma: başlatma/kapatma kararları rules.rs'te ham durum adıyla verilir.
    let state_category = match state.as_str() {
        "Open" | "Submitted" | "Reopened" => StateCategory::Open,
        "In Progress" => StateCategory::InProgress,
        "In Review" | "Testing" => StateCategory::Review,
        "Done" | "Fixed" | "Resolved" | "Closed" => StateCategory::Done,
        _ => StateCategory::Other,
    };
    Some(WorkItem {
        id: id.to_owned(),
        title: item["summary"].as_str().unwrap_or_default().to_owned(),
        description: item["description"].as_str().unwrap_or_default().to_owned(),
        project: item["project"]["shortName"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        kind,
        state,
        state_category,
        url: format!("{}/issue/{}", url, id),
        updated_ms: item["updated"].as_i64().unwrap_or_default(),
        comments: issue_comments(&item["comments"]),
        open_dependencies: open_dependencies(&item["links"]),
    })
}

pub(crate) fn field(issue: &Value, name: &str) -> String {
    issue["customFields"]
        .as_array()
        .and_then(|fields| fields.iter().find(|f| f["name"] == name))
        .and_then(|f| f["value"]["name"].as_str())
        .unwrap_or("")
        .to_string()
}

pub(crate) fn valid_issue_id(value: &str) -> bool {
    value.split_once('-').is_some_and(|(prefix, number)| {
        !prefix.is_empty()
            && prefix
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
    })
}

/// YouTrack yorumlarından insan yorumlarını çıkarır: silinenler, GitLab entegrasyonunun ve
/// uygulamanın kendi yazdığı otomatik yorumlar (MR bağlantısı, benchmark sonucu) atılır.
/// Kapsam çoğu zaman yorumda daraltılır; yalnız açıklamayı okumak bunu kaçırır.
pub fn issue_comments(raw: &Value) -> Vec<IssueComment> {
    let mut out: Vec<IssueComment> = raw
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|c| {
                    if c["deleted"].as_bool().unwrap_or(false) {
                        return None;
                    }
                    let author = c["author"]["login"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let text = c["text"].as_str().unwrap_or_default().trim().to_string();
                    if text.is_empty() || author == "gitlab" || is_own_comment(&text) {
                        return None;
                    }
                    Some(IssueComment {
                        author,
                        created: c["created"].as_i64().unwrap_or_default(),
                        text,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|c| c.created);
    out
}

/// Uygulamanın yazdığı yorum mu. Benchmark yorumunun imzası ürün adını taşır: "Ölçüm Slipway'in ..." (ya da profilin
/// `product` adı); hepsi tanınır.
pub(crate) fn is_own_comment(text: &str) -> bool {
    const BENCH_SIGNATURE: &str = "'in ayrık benchmark yığınında koşuldu";
    text.starts_with("Merge request açıldı:")
        || text.lines().any(|line| line.starts_with("Ölçüm ") && line.contains(BENCH_SIGNATURE))
}

/// YouTrack `links` alanından bu işin bağlı olduğu (depends on) ve çözülmemiş işler.
pub fn open_dependencies(links: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for link in links.as_array().into_iter().flatten() {
        let kind = &link["linkType"];
        let label = match link["direction"].as_str().unwrap_or("") {
            "INWARD" => kind["targetToSource"].as_str(),
            _ => kind["sourceToTarget"].as_str(),
        }
        .unwrap_or("")
        .to_lowercase();
        if !label.contains("depends on") {
            continue;
        }
        for issue in link["issues"].as_array().into_iter().flatten() {
            let resolved = issue["resolved"].as_i64().is_some();
            if let Some(id) = issue["idReadable"].as_str().filter(|_| !resolved) {
                if !out.iter().any(|o| o == id) {
                    out.push(id.to_string());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Issue;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const FIXTURE: &str = include_str!("../tests/fixtures/youtrack-issues.json");

    #[derive(Clone, Debug)]
    struct Request {
        method: String,
        url: reqwest::Url,
        headers: String,
        body: Vec<u8>,
    }

    struct FakeApi {
        base: String,
        requests: Arc<Mutex<Vec<Request>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeApi {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    // Mevcut fake_api kalıbı: her yolun sıradaki yanıtı tüketilir, eşlenmeyen yol 404.
    // Gövde de okunur; yazma sözleşmesini gerçek HTTP isteğinden denetleriz.
    async fn fake_api(mut routes: Vec<(&'static str, u16, String)>) -> FakeApi {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                let header_end = loop {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0, "istek başlıkları tamamlanmadı");
                    bytes.extend_from_slice(&buffer[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0, "istek gövdesi tamamlanmadı");
                    bytes.extend_from_slice(&buffer[..n]);
                }
                let mut first_line = headers.lines().next().unwrap().split_whitespace();
                let method = first_line.next().unwrap().to_owned();
                let url =
                    reqwest::Url::parse(&format!("http://localhost{}", first_line.next().unwrap()))
                        .unwrap();
                let route = routes.iter().position(|(path, _, _)| *path == url.path());
                let (status, body) = route
                    .map(|i| {
                        let (_, status, body) = routes.remove(i);
                        (status, body)
                    })
                    .unwrap_or((404, "unexpected path".into()));
                captured.lock().unwrap().push(Request {
                    method,
                    url,
                    headers,
                    body: bytes[header_end..].to_vec(),
                });
                let response = format!("HTTP/1.1 {} test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, body.len(), body);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        FakeApi {
            base,
            requests,
            task,
        }
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap()
    }

    fn query(request: &Request) -> std::collections::HashMap<String, String> {
        request.url.query_pairs().into_owned().collect()
    }

    #[test]
    fn fixture_conversion_preserves_complete_issue_wire_shape() {
        let raw: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
        let items: Vec<WorkItem> = raw
            .iter()
            .filter_map(|item| work_item_from_value(item, "https://yt"))
            .collect();
        assert_eq!(
            items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["ABC-101", "ABC-102", "ABC-103", "ABC-104", "ABC-105"]
        );
        assert_eq!(items[0].kind, IssueKind::Bug);
        assert_eq!(items[0].state_category, StateCategory::Open);
        assert_eq!(items[3].state_category, StateCategory::Review);
        assert_eq!(items[4].kind, IssueKind::Other("bug".into()));
        assert_eq!(items[4].state_category, StateCategory::Other);
        let issues: Vec<Value> = items
            .into_iter()
            .map(|item| serde_json::to_value(Issue::from(item)).unwrap())
            .collect();
        assert_eq!(
            issues[0],
            json!({
                "id": "ABC-101", "summary": "Boş katalog açıldığında hata mesajı gösterilir",
                "description": "Boş veri kümesinde panonun kapanmasını önle.\nKabul ölçütü: açıklayıcı hata gösterilir.",
                "project": "ABC", "kind": "Bug", "state": "Open", "url": "https://yt/issue/ABC-101", "updated": 1795166000000_i64,
                "mr_url": null, "mr_state": null, "mr_iid": null, "mr_pipeline": null, "mr_merge_status": null, "mr_primary": false,
                "comments": [
                    {"author":"fixture-author","created":1795165200000_i64,"text":"Kabul ölçütü: ürün bağlantısı kopyalanabilir."},
                    {"author":"fixture-reviewer","created":1795165320000_i64,"text":"Paylaşım yalnız seçilen gruba açık olsun.\nAnonim erişim 403 dönmeli."},
                    {"author":"fixture-author","created":1795166000000_i64,"text":"Eş zamanlı ilk not"},
                    {"author":"fixture-reviewer","created":1795166000000_i64,"text":"Eş zamanlı ikinci not"}
                ],
                "open_dependencies": ["ABC-90", "ABC-92"], "auto_start_block": null
            })
        );
        assert_eq!(
            issues[3],
            json!({
                "id":"ABC-104", "summary":"", "description":"", "project":"", "kind":"", "state":"Testing",
                "url":"https://yt/issue/ABC-104", "updated":0,
                "mr_url":null, "mr_state":null, "mr_iid":null, "mr_pipeline":null, "mr_merge_status":null, "mr_primary":false,
                "comments":[], "open_dependencies":[], "auto_start_block":null
            })
        );
        assert_eq!(issues[4]["kind"], "bug");
    }

    #[test]
    fn work_item_categories_do_not_change_provider_labels() {
        for (kind, typed) in [
            ("Bug", IssueKind::Bug),
            ("Feature", IssueKind::Feature),
            ("Task", IssueKind::Task),
            ("Improvement", IssueKind::Other("Improvement".into())),
            ("bug", IssueKind::Other("bug".into())),
        ] {
            let item = work_item_from_value(&json!({"idReadable":"ABC-1","customFields":[{"name":"Type","value":{"name":kind}}]}), "https://yt").unwrap();
            assert_eq!(item.kind, typed);
            assert_eq!(Issue::from(item).kind, kind);
        }
        for (state, category) in [
            ("Open", StateCategory::Open),
            ("In Progress", StateCategory::InProgress),
            ("In Review", StateCategory::Review),
            ("Testing", StateCategory::Review),
            ("Done", StateCategory::Done),
            ("Fixed", StateCategory::Done),
            ("Resolved", StateCategory::Done),
            ("Closed", StateCategory::Done),
            ("Custom", StateCategory::Other),
            ("", StateCategory::Other),
        ] {
            let item = work_item_from_value(&json!({"idReadable":"ABC-1","customFields":[{"name":"State","value":{"name":state}}]}), "https://yt").unwrap();
            assert_eq!(item.state_category, category);
            assert_eq!(Issue::from(item).state, state);
        }
    }

    #[test]
    fn error_kind_comes_from_http_status_even_with_non_json_body() {
        for (code, kind) in [
            (401, TrackerErrorKind::PermissionDenied),
            (403, TrackerErrorKind::PermissionDenied),
            (404, TrackerErrorKind::NotFound),
            (408, TrackerErrorKind::Transient),
            (429, TrackerErrorKind::Transient),
            (500, TrackerErrorKind::Transient),
            (502, TrackerErrorKind::Transient),
            (503, TrackerErrorKind::Transient),
            (400, TrackerErrorKind::Fatal),
            (422, TrackerErrorKind::Fatal),
        ] {
            let message = format!("HTTP {code} <html>HTTP 403 permission denied</html>");
            let error = http_error(reqwest::StatusCode::from_u16(code).unwrap(), message.clone());
            assert_eq!(error.kind, kind);
            assert_eq!(error.to_string(), message);
            assert_eq!(String::from(error), message);
        }
    }

    #[tokio::test]
    async fn assigned_open_preserves_query_path_auth_and_fixture_order() {
        let api = fake_api(vec![("/youtrack/api/issues", 200, FIXTURE.into())]).await;
        let client = client();
        let yt = YouTrack::new(
            &client,
            &format!("{}/youtrack", api.base),
            "fake-token".into(),
        );
        let items = yt.assigned_open().await.unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(
            items[3].state, "Testing",
            "kapalı iş filtrelemesi sorguya eklenmemeli"
        );
        assert_eq!(items[4].id, "ABC-105");
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "GET");
        assert_eq!(request.url.path(), "/youtrack/api/issues");
        assert!(request
            .headers
            .to_lowercase()
            .contains("authorization: bearer fake-token\r\n"));
        assert_eq!(
            query(request),
            [
                ("query", "for: me"),
                ("fields", ISSUE_FIELDS),
                ("$top", "100"),
                ("$skip", "0")
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect()
        );
    }

    #[tokio::test]
    async fn assigned_open_pages_by_raw_count_and_stops_at_500() {
        // Geçersiz kimlikler atılsa bile sayfalama ham yanıt uzunluğuna bakar.
        let full = serde_json::to_string(&vec![json!({"idReadable":"invalid"}); 100]).unwrap();
        let api = fake_api(vec![("/api/issues", 200, full.clone()); 5]).await;
        let client = client();
        assert!(YouTrack::new(&client, &api.base, "fake".into())
            .assigned_open()
            .await
            .unwrap()
            .is_empty());
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests
                .iter()
                .map(|r| query(r)["$skip"].clone())
                .collect::<Vec<_>>(),
            ["0", "100", "200", "300", "400"]
        );
    }

    #[tokio::test]
    async fn assigned_open_stops_after_first_short_page() {
        let full = serde_json::to_string(&vec![json!({"idReadable":"ABC-1"}); 100]).unwrap();
        let api = fake_api(vec![
            ("/api/issues", 200, full),
            ("/api/issues", 200, "[]".into()),
        ])
        .await;
        let client = client();
        assert_eq!(
            YouTrack::new(&client, &api.base, "fake".into())
                .assigned_open()
                .await
                .unwrap()
                .len(),
            100
        );
        assert_eq!(api.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn get_uses_full_fields_and_same_domain_conversion() {
        let raw: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
        let api = fake_api(vec![("/api/issues/ABC-101", 200, raw[0].to_string())]).await;
        let client = client();
        let item = YouTrack::new(&client, &api.base, "fake".into())
            .get("ABC-101")
            .await
            .unwrap();
        assert_eq!(item, work_item_from_value(&raw[0], &api.base).unwrap());
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests[0].method, "GET");
        assert_eq!(query(&requests[0])["fields"], ISSUE_FIELDS);
    }

    #[tokio::test]
    async fn writes_preserve_state_and_markdown_bodies() {
        let api = fake_api(vec![
            ("/api/issues/ABC-101", 200, "{}".into()),
            ("/api/issues/ABC-101/comments", 200, "{}".into()),
        ])
        .await;
        let client = client();
        let yt = YouTrack::new(&client, &api.base, "fake".into());
        yt.set_state("ABC-101", "In Review").await.unwrap();
        let markdown = "## Ölçüm\n**sonuç**: `başarılı`\n\"alıntı\"";
        yt.comment("ABC-101", markdown).await.unwrap();
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.method == "POST"));
        assert_eq!(query(&requests[0])["fields"], STATE_FIELDS);
        assert_eq!(
            serde_json::from_slice::<Value>(&requests[0].body).unwrap(),
            json!({
                "customFields": [{"name":"State","$type":"StateIssueCustomField","value":{"name":"In Review"}}]
            })
        );
        assert_eq!(query(&requests[1])["fields"], "id");
        assert_eq!(
            serde_json::from_slice::<Value>(&requests[1].body).unwrap(),
            json!({"text":markdown})
        );
        assert!(requests.iter().all(|r| r
            .headers
            .to_lowercase()
            .contains("authorization: bearer fake\r\n")));
    }

    #[tokio::test]
    async fn http_errors_classify_every_operation_and_keep_legacy_messages() {
        for (status, kind) in [
            (401, TrackerErrorKind::PermissionDenied),
            (403, TrackerErrorKind::PermissionDenied),
            (404, TrackerErrorKind::NotFound),
            (408, TrackerErrorKind::Transient),
            (429, TrackerErrorKind::Transient),
            (503, TrackerErrorKind::Transient),
            (400, TrackerErrorKind::Fatal),
        ] {
            let body = "ğ".repeat(210);
            let api = fake_api(vec![
                ("/api/issues", status, body.clone()),
                ("/api/issues/ABC-1", status, body.clone()),
                ("/api/issues/ABC-1", status, body.clone()),
                ("/api/issues/ABC-1/comments", status, body),
            ])
            .await;
            let client = client();
            let yt = YouTrack::new(&client, &api.base, "fake".into());
            let errors = [
                yt.assigned_open().await.unwrap_err(),
                yt.get("ABC-1").await.unwrap_err(),
                yt.set_state("ABC-1", "Done").await.unwrap_err(),
                yt.comment("ABC-1", "not").await.unwrap_err(),
            ];
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            for error in &errors {
                assert_eq!(error.kind, kind, "{error}");
            }
            assert_eq!(errors[0].message, format!("YouTrack HTTP {}", status));
            assert_eq!(errors[1].message, errors[0].message);
            assert_eq!(
                errors[2].message,
                format!("HTTP {} {}", status, "ğ".repeat(200))
            );
            assert_eq!(errors[3].message, format!("HTTP {}", status));
        }
    }

    #[tokio::test]
    async fn invalid_json_and_missing_identity_are_fatal() {
        let api = fake_api(vec![
            ("/api/issues", 200, "<html>".into()),
            ("/api/issues/ABC-1", 200, "{}".into()),
        ])
        .await;
        let client = client();
        let yt = YouTrack::new(&client, &api.base, "fake".into());
        assert_eq!(
            yt.assigned_open().await.unwrap_err().kind,
            TrackerErrorKind::Fatal
        );
        assert_eq!(
            yt.get("ABC-1").await.unwrap_err().kind,
            TrackerErrorKind::Fatal
        );
    }

    #[tokio::test]
    async fn connection_errors_are_transient() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let client = client();
        let yt = YouTrack::new(&client, &base, "fake".into());
        assert_eq!(
            yt.assigned_open().await.unwrap_err().kind,
            TrackerErrorKind::Transient
        );
    }

    #[tokio::test]
    async fn probe_preserves_two_checks_and_their_queries() {
        let api = fake_api(vec![
            ("/api/issues", 200, r#"[{"idReadable":"ABC-1"}]"#.into()),
            (
                "/api/issues/ABC-1",
                200,
                r#"{"customFields":[{"name":"State"}]}"#.into(),
            ),
        ])
        .await;
        let client = client();
        let checks = YouTrack::new(&client, &api.base, "fake".into())
            .probe()
            .await;
        assert_eq!(
            serde_json::to_value(checks).unwrap(),
            json!([
                {"name":"YouTrack API","ok":true,"detail":"HTTP 200 OK"},
                {"name":"YouTrack alanları","ok":true,"detail":"ABC-1 · State alanı okunuyor"}
            ])
        );
        let requests = api.requests.lock().unwrap();
        assert!(requests.iter().all(|r| r.method == "GET"));
        assert_eq!(
            query(&requests[0]),
            [
                ("query", "for: me"),
                ("fields", "idReadable"),
                ("$top", "1")
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect()
        );
        assert_eq!(query(&requests[1])["fields"], STATE_FIELDS);
    }

    #[tokio::test]
    async fn probe_preserves_empty_malformed_and_denied_behavior() {
        for (status, body, ok) in [
            (200, "[]", true),
            (200, "bad json", true),
            (403, "denied", false),
        ] {
            let api = fake_api(vec![("/api/issues", status, body.into())]).await;
            let client = client();
            let checks = YouTrack::new(&client, &api.base, "fake".into())
                .probe()
                .await;
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].ok, ok);
            assert_eq!(api.requests.lock().unwrap().len(), 1);
        }
        for (status, body, detail) in [
            (200, "{}", "State alanı görünmüyor"),
            (200, "bad json", "State alanı görünmüyor"),
            (403, "denied", "HTTP 403 Forbidden"),
        ] {
            let api = fake_api(vec![
                ("/api/issues", 200, r#"[{"idReadable":"ABC-1"}]"#.into()),
                ("/api/issues/ABC-1", status, body.into()),
            ])
            .await;
            let client = client();
            let checks = YouTrack::new(&client, &api.base, "fake".into())
                .probe()
                .await;
            assert_eq!(checks.len(), 2);
            assert!(!checks[1].ok);
            assert_eq!(checks[1].detail, detail);
        }
    }
}
