//! Jira iş takip sağlayıcısı: Jira Cloud (REST v3, e-posta + API belirteci) ve Jira Data Center/Server
//! (REST v2, kişisel erişim belirteci). Sağlayıcı JSON'u burada iş modeline çevrilir.

use crate::domain::{
    IssueComment, IssueKind, StateCategory, TrackerError, TrackerErrorKind, WorkItem,
};
use crate::model::CheckResult;
use crate::providers::{BoxFuture, IssueTracker, TrackerKind};
use reqwest::Method;
use serde_json::{json, Value};
use std::borrow::Borrow;

/// `tracker.query` boşsa kullanılan JQL.
pub const DEFAULT_JQL: &str =
    "assignee = currentUser() AND statusCategory != Done ORDER BY updated ASC";
const ISSUE_FIELDS: &str = "summary,description,project,issuetype,status,updated,comment,issuelinks";
const PROBE_FIELDS: &str = "summary,status,issuetype";
const PAGE_SIZE: usize = 100;
/// YouTrack ile aynı üst sınır: tek eşitlemede en fazla 500 iş.
const MAX_ISSUES: usize = 500;
/// İşe eklenen son yorum sayısı.
const MAX_COMMENTS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    Cloud,
    DataCenter,
}

/// Uygulamada istemciyi sahiplenir (`Arc<dyn IssueTracker>`); testler ödünç istemciyle kurabilir.
pub struct Jira<C = reqwest::Client> {
    client: C,
    url: String,
    flavor: Flavor,
    /// Jira Cloud Basic kimlik doğrulamasının kullanıcı adı.
    email: String,
    token: String,
    query: String,
    project: String,
}

impl<C: Borrow<reqwest::Client>> Jira<C> {
    pub fn cloud(client: C, url: &str, email: &str, token: String) -> Self {
        Self::new(client, url, Flavor::Cloud, email.trim(), token)
    }

    pub fn data_center(client: C, url: &str, token: String) -> Self {
        Self::new(client, url, Flavor::DataCenter, "", token)
    }

    fn new(client: C, url: &str, flavor: Flavor, email: &str, token: String) -> Self {
        Self {
            client,
            url: url.trim_end_matches('/').to_owned(),
            flavor,
            email: email.to_owned(),
            token,
            query: DEFAULT_JQL.into(),
            project: String::new(),
        }
    }

    /// Atanan işler JQL'i; boşsa ya da YouTrack varsayılanı (`for: me`) kalmışsa varsayılan JQL kullanılır.
    pub fn with_query(mut self, query: &str) -> Self {
        let query = query.trim();
        if !query.is_empty() && !query.eq_ignore_ascii_case("for: me") {
            self.query = query.to_owned();
        }
        self
    }

    /// Proje anahtarı süzgeci (`tracker.project`); boşsa süzülmez.
    pub fn with_project(mut self, project: &str) -> Self {
        self.project = project.trim().to_owned();
        self
    }

    /// Aramada kullanılan JQL: proje süzgeci koşulun önüne eklenir, `ORDER BY` sonda kalır.
    pub fn jql(&self) -> String {
        if self.project.is_empty() {
            return self.query.clone();
        }
        let (condition, order) = split_order_by(&self.query);
        let project = format!(
            "project = \"{}\"",
            self.project.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let condition = condition.trim();
        let mut jql = if condition.is_empty() {
            project
        } else {
            format!("{project} AND ({condition})")
        };
        if let Some(order) = order {
            jql.push(' ');
            jql.push_str(order.trim());
        }
        jql
    }

    fn api(&self, path: &str) -> String {
        let version = match self.flavor {
            Flavor::Cloud => "3",
            Flavor::DataCenter => "2",
        };
        format!("{}/rest/api/{}/{}", self.url, version, path)
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let builder = self
            .client
            .borrow()
            .request(method, self.api(path))
            .header(reqwest::header::ACCEPT, "application/json");
        match self.flavor {
            Flavor::Cloud => builder.basic_auth(&self.email, Some(&self.token)),
            Flavor::DataCenter => builder.bearer_auth(&self.token),
        }
    }

    async fn send(&self, builder: reqwest::RequestBuilder) -> Result<Value, TrackerError> {
        let response = builder.send().await.map_err(transport_error)?;
        let status = response.status();
        let text = response.text().await.map_err(transport_error)?;
        if !status.is_success() {
            let detail = error_detail(&text);
            let message = if detail.is_empty() {
                format!("Jira HTTP {status}")
            } else {
                format!("Jira HTTP {status}: {detail}")
            };
            return Err(http_error(status, message));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|error| TrackerError {
            kind: TrackerErrorKind::Fatal,
            message: format!("Jira yanıtı okunamadı: {error}"),
        })
    }

    async fn search_page(&self, jql: &str, fields: &str, max: usize, cursor: Option<&str>) -> Result<Value, TrackerError> {
        let mut params = vec![
            ("jql", jql.to_owned()),
            ("fields", fields.to_owned()),
            ("maxResults", max.to_string()),
        ];
        let path = match self.flavor {
            // Eski `/rest/api/3/search` kaldırıldı; yeni uç `nextPageToken` ile sayfalar.
            Flavor::Cloud => {
                if let Some(token) = cursor {
                    params.push(("nextPageToken", token.to_owned()));
                }
                "search/jql"
            }
            Flavor::DataCenter => {
                params.push(("startAt", cursor.unwrap_or("0").to_owned()));
                "search"
            }
        };
        self.send(self.request(Method::GET, path).query(&params)).await
    }

    /// Bana atanmış açık işler (JQL'e göre), en fazla 500.
    pub async fn assigned_open(&self) -> Result<Vec<WorkItem>, TrackerError> {
        let jql = self.jql();
        let mut output = Vec::new();
        let mut seen = 0usize;
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .search_page(&jql, ISSUE_FIELDS, PAGE_SIZE, cursor.as_deref())
                .await?;
            let issues = page["issues"].as_array().ok_or_else(|| TrackerError {
                kind: TrackerErrorKind::Fatal,
                message: "Jira arama yanıtında iş listesi yok.".into(),
            })?;
            seen += issues.len();
            output.extend(issues.iter().filter_map(|issue| work_item_from_value(issue, &self.url)));
            if issues.is_empty() || seen >= MAX_ISSUES {
                break;
            }
            cursor = match self.flavor {
                Flavor::Cloud => page["nextPageToken"]
                    .as_str()
                    .filter(|token| !token.is_empty() && page["isLast"].as_bool() != Some(true))
                    .map(str::to_owned),
                Flavor::DataCenter => {
                    let start = page["startAt"].as_u64().unwrap_or(0) as usize + issues.len();
                    let more = match page["total"].as_u64() {
                        Some(total) => (start as u64) < total,
                        None => issues.len() >= PAGE_SIZE,
                    };
                    more.then(|| start.to_string())
                }
            };
            if cursor.is_none() {
                break;
            }
        }
        Ok(output)
    }

    pub async fn get(&self, id: &str) -> Result<WorkItem, TrackerError> {
        let key = checked_key(id)?;
        let issue = self
            .send(self.request(Method::GET, &format!("issue/{key}")).query(&[("fields", ISSUE_FIELDS)]))
            .await?;
        work_item_from_value(&issue, &self.url).ok_or_else(|| TrackerError {
            kind: TrackerErrorKind::Fatal,
            message: "Jira yanıtında geçersiz iş anahtarı.".into(),
        })
    }

    /// Jira'da durum doğrudan yazılmaz: hedefe giden geçiş bulunur ve uygulanır.
    pub async fn set_state(&self, id: &str, state: &str) -> Result<(), TrackerError> {
        let key = checked_key(id)?;
        let path = format!("issue/{key}/transitions");
        let data = self.send(self.request(Method::GET, &path)).await?;
        let transitions = data["transitions"].as_array().cloned().unwrap_or_default();
        if let Some(transition) = find_transition(&transitions, state) {
            self.send(self.request(Method::POST, &path).json(&json!({ "transition": { "id": transition } })))
                .await?;
            return Ok(());
        }
        // İş zaten hedef durumdaysa geçiş listesinde görünmez; bu bir hata değildir.
        let issue = self
            .send(self.request(Method::GET, &format!("issue/{key}")).query(&[("fields", "status")]))
            .await?;
        let current = issue["fields"]["status"]["name"].as_str().unwrap_or_default();
        if current.trim().eq_ignore_ascii_case(state.trim()) {
            return Ok(());
        }
        let options: Vec<&str> = transitions
            .iter()
            .filter_map(|t| t["to"]["name"].as_str().or_else(|| t["name"].as_str()))
            .collect();
        Err(TrackerError {
            kind: TrackerErrorKind::Fatal,
            message: format!(
                "Jira: {key} işini \"{}\" durumuna alan geçiş yok (şu an: {}; olası: {}).",
                state.trim(),
                if current.is_empty() { "bilinmiyor" } else { current },
                if options.is_empty() { "yok".into() } else { options.join(", ") }
            ),
        })
    }

    /// Cloud'da Markdown ADF'ye, Data Center'da wiki biçimine çevrilir.
    pub async fn comment(&self, id: &str, markdown: &str) -> Result<(), TrackerError> {
        let key = checked_key(id)?;
        let body = match self.flavor {
            Flavor::Cloud => json!({ "body": markdown_to_adf(markdown) }),
            Flavor::DataCenter => json!({ "body": markdown_to_wiki(markdown) }),
        };
        self.send(self.request(Method::POST, &format!("issue/{key}/comment")).json(&body))
            .await?;
        Ok(())
    }

    pub async fn probe(&self) -> Vec<CheckResult> {
        let mut checks = Vec::new();
        match self.send(self.request(Method::GET, "myself")).await {
            Ok(me) => {
                let who = ["displayName", "emailAddress", "name"]
                    .iter()
                    .find_map(|key| me[*key].as_str().filter(|v| !v.is_empty()))
                    .unwrap_or("kullanıcı");
                checks.push(check("Jira API", true, format!("Giriş yapıldı: {who}")));
            }
            Err(error) => {
                checks.push(check("Jira API", false, error.message));
                return checks;
            }
        }
        match self.search_page(&self.jql(), PROBE_FIELDS, 1, None).await {
            Ok(page) => {
                let first = page["issues"].as_array().and_then(|issues| issues.first());
                checks.push(check(
                    "Jira arama",
                    page["issues"].is_array(),
                    match first {
                        Some(_) => "JQL çalışıyor".into(),
                        None if page["issues"].is_array() => "JQL çalışıyor · atanmış açık iş yok".into(),
                        None => "Arama yanıtı okunamadı".into(),
                    },
                ));
                if let Some(issue) = first {
                    let key = issue["key"].as_str().unwrap_or("?");
                    let fields = &issue["fields"];
                    let ok = fields["status"]["name"].is_string() && fields["issuetype"]["name"].is_string();
                    checks.push(check(
                        "Jira alanları",
                        ok,
                        if ok {
                            format!("{key} · durum ve iş tipi okunuyor")
                        } else {
                            "Durum ya da iş tipi alanı görünmüyor".into()
                        },
                    ));
                }
            }
            Err(error) => checks.push(check("Jira arama", false, error.message)),
        }
        checks
    }
}

impl<C: Borrow<reqwest::Client> + Send + Sync> IssueTracker for Jira<C> {
    fn kind(&self) -> TrackerKind {
        match self.flavor {
            Flavor::Cloud => TrackerKind::JiraCloud,
            Flavor::DataCenter => TrackerKind::JiraDc,
        }
    }
    fn assigned_open(&self) -> BoxFuture<'_, Result<Vec<WorkItem>, TrackerError>> {
        Box::pin(Jira::assigned_open(self))
    }
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<WorkItem, TrackerError>> {
        Box::pin(Jira::get(self, id))
    }
    fn set_state<'a>(&'a self, id: &'a str, state: &'a str) -> BoxFuture<'a, Result<(), TrackerError>> {
        Box::pin(Jira::set_state(self, id, state))
    }
    fn comment<'a>(&'a self, id: &'a str, markdown: &'a str) -> BoxFuture<'a, Result<(), TrackerError>> {
        Box::pin(Jira::comment(self, id, markdown))
    }
    fn probe(&self) -> BoxFuture<'_, Vec<CheckResult>> {
        Box::pin(Jira::probe(self))
    }
    fn issue_url(&self, id: &str) -> String {
        format!("{}/browse/{}", self.url, id)
    }
    fn valid_issue_id(&self, id: &str) -> bool {
        valid_issue_id(id)
    }
}

fn check(name: &str, ok: bool, detail: String) -> CheckResult {
    CheckResult { name: name.into(), ok, detail }
}

fn checked_key(id: &str) -> Result<&str, TrackerError> {
    if valid_issue_id(id) {
        Ok(id)
    } else {
        Err(TrackerError {
            kind: TrackerErrorKind::Fatal,
            message: format!("Geçersiz Jira anahtarı: {id}"),
        })
    }
}

fn split_order_by(query: &str) -> (&str, Option<&str>) {
    // ASCII küçültme bayt konumlarını korur.
    match query.to_ascii_lowercase().rfind("order by") {
        Some(index) => (&query[..index], Some(&query[index..])),
        None => (query, None),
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
    TrackerError { kind, message: error.to_string() }
}

/// Jira hata gövdesi (`errorMessages`, `errors`) okunur; değilse metnin ilk 200 karakteri.
fn error_detail(text: &str) -> String {
    if let Ok(body) = serde_json::from_str::<Value>(text) {
        let mut parts: Vec<String> = body["errorMessages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m.as_str().map(str::to_owned))
            .collect();
        if let Some(errors) = body["errors"].as_object() {
            parts.extend(errors.iter().map(|(field, m)| format!("{field}: {}", m.as_str().unwrap_or_default())));
        }
        if !parts.is_empty() {
            return parts.join("; ").chars().take(200).collect();
        }
    }
    text.trim().chars().take(200).collect()
}

/// Jira anahtarı: büyük harfle başlayan proje anahtarı (harf, rakam, alt çizgi), tire, sayı.
pub fn valid_issue_id(value: &str) -> bool {
    value.split_once('-').is_some_and(|(prefix, number)| {
        prefix.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && prefix.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
    })
}

pub(crate) fn work_item_from_value(issue: &Value, url: &str) -> Option<WorkItem> {
    let key = issue["key"].as_str().filter(|key| valid_issue_id(key))?;
    let fields = &issue["fields"];
    let state = fields["status"]["name"].as_str().unwrap_or_default().to_owned();
    Some(WorkItem {
        id: key.to_owned(),
        title: fields["summary"].as_str().unwrap_or_default().to_owned(),
        description: rich_text(&fields["description"]),
        project: fields["project"]["key"].as_str().unwrap_or_default().to_owned(),
        kind: issue_kind(fields["issuetype"]["name"].as_str().unwrap_or_default()),
        state_category: state_category(
            fields["status"]["statusCategory"]["key"].as_str().unwrap_or_default(),
            &state,
        ),
        state,
        url: format!("{url}/browse/{key}"),
        updated_ms: parse_time(&fields["updated"]),
        comments: issue_comments(&fields["comment"]["comments"]),
        open_dependencies: open_dependencies(&fields["issuelinks"]),
    })
}

fn issue_kind(name: &str) -> IssueKind {
    match name.trim().to_lowercase().as_str() {
        "bug" | "defect" => IssueKind::Bug,
        "story" | "user story" | "feature" | "new feature" => IssueKind::Feature,
        "task" | "sub-task" | "subtask" => IssueKind::Task,
        _ => IssueKind::Other(name.to_owned()),
    }
}

fn state_category(key: &str, name: &str) -> StateCategory {
    match key {
        "new" => StateCategory::Open,
        "indeterminate" => {
            let name = name.to_lowercase();
            if ["review", "test", "qa"].iter().any(|word| name.contains(word)) {
                StateCategory::Review
            } else {
                StateCategory::InProgress
            }
        }
        "done" => StateCategory::Done,
        _ => StateCategory::Other,
    }
}

/// Cloud ADF nesnesi Markdown'a çevrilir; Data Center düz metni olduğu gibi kalır.
fn rich_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(_) => adf_to_markdown(value),
        _ => String::new(),
    }
}

fn parse_time(value: &Value) -> i64 {
    let Some(text) = value.as_str() else { return 0 };
    chrono::DateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f%z")
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(text))
        .map(|time| time.timestamp_millis())
        .unwrap_or_default()
}

/// İnsan yorumları (eskiden yeniye, son 20): boşlar, GitLab entegrasyonu ve uygulamanın kendi yorumları atılır.
pub fn issue_comments(raw: &Value) -> Vec<IssueComment> {
    let mut out: Vec<IssueComment> = raw
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|comment| {
            let author_value = &comment["author"];
            let author = ["name", "displayName", "accountId"]
                .iter()
                .find_map(|key| author_value[*key].as_str().filter(|v| !v.is_empty()))
                .unwrap_or_default()
                .to_owned();
            let text = rich_text(&comment["body"]).trim().to_owned();
            if text.is_empty() || author.eq_ignore_ascii_case("gitlab") || crate::youtrack::is_own_comment(&text) {
                return None;
            }
            Some(IssueComment { author, created: parse_time(&comment["created"]), text })
        })
        .collect();
    out.sort_by_key(|c| c.created);
    if out.len() > MAX_COMMENTS {
        out.drain(..out.len() - MAX_COMMENTS);
    }
    out
}

/// Bu işi engelleyen (is blocked by / depends on) ve henüz bitmemiş işler.
pub fn open_dependencies(links: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for link in links.as_array().into_iter().flatten() {
        let kind = &link["type"];
        let (label, other) = if link["inwardIssue"].is_object() {
            (kind["inward"].as_str(), &link["inwardIssue"])
        } else if link["outwardIssue"].is_object() {
            (kind["outward"].as_str(), &link["outwardIssue"])
        } else {
            continue;
        };
        let label = label.unwrap_or_default().to_lowercase();
        if !(label.contains("is blocked by") || label.contains("depends on")) {
            continue;
        }
        let done = other["fields"]["status"]["statusCategory"]["key"] == "done";
        if let Some(key) = other["key"].as_str().filter(|_| !done) {
            if !out.iter().any(|o| o == key) {
                out.push(key.to_owned());
            }
        }
    }
    out
}

/// Hedef duruma giden geçiş: önce hedef durum adı, sonra geçiş adı, en son durum kategorisi.
pub fn find_transition(transitions: &[Value], target: &str) -> Option<String> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let id = |t: &Value| match &t["id"] {
        Value::String(id) => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    };
    let named = |key: &str| {
        transitions
            .iter()
            .find(|t| t_str(t, key).is_some_and(|name| name.trim().eq_ignore_ascii_case(target)))
    };
    if let Some(found) = named("to").or_else(|| named("name")) {
        return id(found);
    }
    let category = target_category(target)?;
    transitions
        .iter()
        .find(|t| t["to"]["statusCategory"]["key"] == category)
        .and_then(id)
}

fn t_str<'a>(transition: &'a Value, key: &str) -> Option<&'a str> {
    match key {
        "to" => transition["to"]["name"].as_str(),
        _ => transition[key].as_str(),
    }
}

/// Ayardaki durum adı Jira'da yoksa kategoriye düşülür (ör. YouTrack alışkanlığıyla "Open").
fn target_category(target: &str) -> Option<&'static str> {
    match target.to_lowercase().as_str() {
        "new" | "to do" | "todo" | "open" | "reopened" | "backlog" | "submitted" => Some("new"),
        "indeterminate" | "in progress" => Some("indeterminate"),
        "done" | "closed" | "resolved" | "fixed" | "complete" | "completed" => Some("done"),
        _ => None,
    }
}

// ── Markdown satır içi öğeleri (ADF ve wiki ortak) ──────────────────────────

#[derive(Debug, PartialEq)]
enum Inline<'a> {
    Text(String),
    Code(&'a str),
    Strong(&'a str),
    Link { label: &'a str, href: &'a str },
}

fn inline_tokens(text: &str) -> Vec<Inline<'_>> {
    let mut tokens = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    let flush = |plain: &mut String, tokens: &mut Vec<Inline<'_>>| {
        if !plain.is_empty() {
            tokens.push(Inline::Text(std::mem::take(plain)));
        }
    };
    while let Some(c) = rest.chars().next() {
        if c == '`' {
            if let Some(end) = rest[1..].find('`').filter(|end| *end > 0) {
                flush(&mut plain, &mut tokens);
                tokens.push(Inline::Code(&rest[1..1 + end]));
                rest = &rest[end + 2..];
                continue;
            }
        } else if rest.starts_with("**") {
            if let Some(end) = rest[2..].find("**").filter(|end| *end > 0) {
                flush(&mut plain, &mut tokens);
                tokens.push(Inline::Strong(&rest[2..2 + end]));
                rest = &rest[end + 4..];
                continue;
            }
        } else if c == '[' {
            if let Some(close) = rest.find("](") {
                let label = &rest[1..close];
                if let Some(end) = rest[close + 2..].find(')') {
                    let href = &rest[close + 2..close + 2 + end];
                    if !label.is_empty()
                        && !label.contains(['[', ']', '\n'])
                        && !href.is_empty()
                        && !href.contains(char::is_whitespace)
                    {
                        flush(&mut plain, &mut tokens);
                        tokens.push(Inline::Link { label, href });
                        rest = &rest[close + 3 + end..];
                        continue;
                    }
                }
            }
        } else if rest.starts_with("https://") || rest.starts_with("http://") {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let url = rest[..end].trim_end_matches(['.', ',', ';', ':', ')', '!', '?']);
            flush(&mut plain, &mut tokens);
            tokens.push(Inline::Link { label: url, href: url });
            rest = &rest[url.len()..];
            continue;
        }
        plain.push(c);
        rest = &rest[c.len_utf8()..];
    }
    flush(&mut plain, &mut tokens);
    tokens
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let level = line.chars().take_while(|c| *c == '#').count();
    let text = line[level..].strip_prefix(' ')?;
    (1..=6).contains(&level).then(|| (level, text.trim()))
}

fn bullet_item(line: &str) -> Option<&str> {
    ["- ", "* ", "+ "].iter().find_map(|marker| line.strip_prefix(marker))
}

fn ordered_item(line: &str) -> Option<&str> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    line[digits..].strip_prefix(". ").or_else(|| line[digits..].strip_prefix(") "))
}

// ── Markdown → ADF (Jira Cloud yorum gövdesi) ──────────────────────────────

fn adf_text(text: &str, marks: Value) -> Value {
    if marks.as_array().is_some_and(|m| !m.is_empty()) {
        json!({ "type": "text", "text": text, "marks": marks })
    } else {
        json!({ "type": "text", "text": text })
    }
}

fn adf_inline(text: &str) -> Vec<Value> {
    inline_tokens(text)
        .into_iter()
        .map(|token| match token {
            Inline::Text(text) => adf_text(&text, json!([])),
            Inline::Code(code) => adf_text(code, json!([{ "type": "code" }])),
            Inline::Strong(text) => adf_text(text, json!([{ "type": "strong" }])),
            Inline::Link { label, href } => adf_text(label, json!([{ "type": "link", "attrs": { "href": href } }])),
        })
        .collect()
}

fn adf_paragraph(lines: &[&str]) -> Value {
    let mut content = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            content.push(json!({ "type": "hardBreak" }));
        }
        content.extend(adf_inline(line));
    }
    json!({ "type": "paragraph", "content": content })
}

/// Basit Markdown'ı ADF belgesine çevirir: paragraf, başlık, madde/sıralı liste, kod bloğu, satır içi kod,
/// kalın ve bağlantı. Tanınmayan sözdizimi düz metin kalır.
pub fn markdown_to_adf(markdown: &str) -> Value {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut content: Vec<Value> = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let flush = |paragraph: &mut Vec<&str>, content: &mut Vec<Value>| {
        if !paragraph.is_empty() {
            content.push(adf_paragraph(paragraph));
            paragraph.clear();
        }
    };
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some(language) = trimmed.strip_prefix("```") {
            flush(&mut paragraph, &mut content);
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i]);
                i += 1;
            }
            i += 1; // kapanış çiti (yoksa belge sonu)
            let mut block = json!({ "type": "codeBlock", "content": [] });
            if !language.trim().is_empty() {
                block["attrs"] = json!({ "language": language.trim() });
            }
            let code = code.join("\n");
            if !code.is_empty() {
                block["content"] = json!([{ "type": "text", "text": code }]);
            }
            content.push(block);
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut paragraph, &mut content);
            i += 1;
            continue;
        }
        if let Some((level, text)) = heading(trimmed) {
            flush(&mut paragraph, &mut content);
            content.push(json!({ "type": "heading", "attrs": { "level": level }, "content": adf_inline(text) }));
            i += 1;
            continue;
        }
        let lists: [(&str, fn(&str) -> Option<&str>); 2] = [("bulletList", bullet_item), ("orderedList", ordered_item)];
        if let Some((list_type, item)) = lists.into_iter().find(|(_, item)| item(trimmed).is_some()) {
            flush(&mut paragraph, &mut content);
            let mut items = Vec::new();
            while let Some(text) = lines.get(i).and_then(|line| item(line.trim())) {
                items.push(json!({ "type": "listItem", "content": [adf_paragraph(&[text])] }));
                i += 1;
            }
            content.push(json!({ "type": list_type, "content": items }));
            continue;
        }
        paragraph.push(trimmed);
        i += 1;
    }
    flush(&mut paragraph, &mut content);
    if content.is_empty() {
        content.push(json!({ "type": "paragraph", "content": [] }));
    }
    json!({ "type": "doc", "version": 1, "content": content })
}

// ── Markdown → wiki (Jira Data Center yorum gövdesi) ───────────────────────

fn wiki_inline(text: &str) -> String {
    inline_tokens(text)
        .into_iter()
        .map(|token| match token {
            Inline::Text(text) => text,
            Inline::Code(code) => format!("{{{{{code}}}}}"),
            Inline::Strong(text) => format!("*{text}*"),
            Inline::Link { label, href } if label == href => href.to_owned(),
            Inline::Link { label, href } => format!("[{label}|{href}]"),
        })
        .collect()
}

/// Data Center yorumları wiki biçimindedir: başlık `h2.`, madde `*`, sıralı `#`, kod `{code}`, satır içi `{{x}}`.
pub fn markdown_to_wiki(markdown: &str) -> String {
    let mut out = Vec::new();
    let mut in_code = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if let Some(language) = trimmed.strip_prefix("```") {
            out.push(if in_code || language.trim().is_empty() {
                "{code}".to_owned()
            } else {
                format!("{{code:{}}}", language.trim())
            });
            in_code = !in_code;
            continue;
        }
        if in_code {
            out.push(line.to_owned());
            continue;
        }
        let depth = (line.len() - line.trim_start().len()) / 2 + 1;
        out.push(if let Some((level, text)) = heading(trimmed) {
            format!("h{level}. {}", wiki_inline(text))
        } else if let Some(text) = bullet_item(trimmed) {
            format!("{} {}", "*".repeat(depth), wiki_inline(text))
        } else if let Some(text) = ordered_item(trimmed) {
            format!("{} {}", "#".repeat(depth), wiki_inline(text))
        } else {
            wiki_inline(line)
        });
    }
    out.join("\n")
}

// ── ADF → Markdown (Cloud açıklama ve yorumları) ───────────────────────────

/// ADF belgesini okunur Markdown'a çevirir; bilinmeyen düğümlerin metni korunur.
pub fn adf_to_markdown(document: &Value) -> String {
    let mut out = String::new();
    adf_blocks(&document["content"], &mut out, 0);
    out.trim_end().to_owned()
}

fn adf_blocks(content: &Value, out: &mut String, depth: usize) {
    for node in content.as_array().into_iter().flatten() {
        adf_block(node, out, depth);
    }
}

fn adf_block(node: &Value, out: &mut String, depth: usize) {
    match node["type"].as_str().unwrap_or_default() {
        "paragraph" => {
            out.push_str(&adf_inline_text(&node["content"]));
            out.push_str("\n\n");
        }
        "heading" => {
            let level = node["attrs"]["level"].as_u64().unwrap_or(1).clamp(1, 6) as usize;
            out.push_str(&format!("{} {}\n\n", "#".repeat(level), adf_inline_text(&node["content"])));
        }
        list @ ("bulletList" | "orderedList") => {
            let start = node["attrs"]["order"].as_u64().unwrap_or(1);
            for (index, item) in node["content"].as_array().into_iter().flatten().enumerate() {
                let marker = if list == "orderedList" { format!("{}. ", start + index as u64) } else { "- ".into() };
                let indent = "  ".repeat(depth);
                let mut first = true;
                for child in item["content"].as_array().into_iter().flatten() {
                    if matches!(child["type"].as_str(), Some("bulletList" | "orderedList")) {
                        adf_block(child, out, depth + 1);
                        continue;
                    }
                    let mut text = String::new();
                    adf_block(child, &mut text, depth + 1);
                    for line in text.trim_end().lines() {
                        out.push_str(&indent);
                        out.push_str(if first { &marker } else { "  " });
                        out.push_str(line);
                        out.push('\n');
                        first = false;
                    }
                }
            }
            if depth == 0 {
                out.push('\n');
            }
        }
        "codeBlock" => {
            let language = node["attrs"]["language"].as_str().unwrap_or_default();
            out.push_str(&format!("```{language}\n{}\n```\n\n", adf_inline_text(&node["content"])));
        }
        "blockquote" => {
            let mut inner = String::new();
            adf_blocks(&node["content"], &mut inner, depth);
            for line in inner.trim_end().lines() {
                out.push_str("> ");
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
        }
        "rule" => out.push_str("---\n\n"),
        "table" => {
            for row in node["content"].as_array().into_iter().flatten() {
                let cells: Vec<String> = row["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|cell| {
                        let mut text = String::new();
                        adf_blocks(&cell["content"], &mut text, depth);
                        text.split_whitespace().collect::<Vec<_>>().join(" ")
                    })
                    .collect();
                out.push_str(&format!("| {} |\n", cells.join(" | ")));
            }
            out.push('\n');
        }
        _ if node["content"].is_array() => adf_blocks(&node["content"], out, depth),
        _ => {
            let text = adf_inline_text(&Value::Array(vec![node.clone()]));
            if !text.is_empty() {
                out.push_str(&text);
                out.push_str("\n\n");
            }
        }
    }
}

fn adf_inline_text(content: &Value) -> String {
    let mut out = String::new();
    for node in content.as_array().into_iter().flatten() {
        match node["type"].as_str().unwrap_or_default() {
            "text" => {
                let mut text = node["text"].as_str().unwrap_or_default().to_owned();
                for mark in node["marks"].as_array().into_iter().flatten() {
                    text = match mark["type"].as_str().unwrap_or_default() {
                        "code" => format!("`{text}`"),
                        "strong" => format!("**{text}**"),
                        "em" => format!("*{text}*"),
                        "strike" => format!("~~{text}~~"),
                        "link" => match mark["attrs"]["href"].as_str() {
                            Some(href) if href == text => text,
                            Some(href) => format!("[{text}]({href})"),
                            None => text,
                        },
                        _ => text,
                    };
                }
                out.push_str(&text);
            }
            "hardBreak" => out.push('\n'),
            "mention" | "emoji" => out.push_str(
                node["attrs"]["text"].as_str().or_else(|| node["attrs"]["shortName"].as_str()).unwrap_or_default(),
            ),
            "inlineCard" | "blockCard" => out.push_str(node["attrs"]["url"].as_str().unwrap_or_default()),
            _ => out.push_str(&adf_inline_text(&node["content"])),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const CLOUD_PAGE_1: &str = include_str!("../tests/fixtures/jira-cloud-search-page1.json");
    const CLOUD_PAGE_2: &str = include_str!("../tests/fixtures/jira-cloud-search-page2.json");
    const DC_PAGE_1: &str = include_str!("../tests/fixtures/jira-dc-search-page1.json");
    const DC_PAGE_2: &str = include_str!("../tests/fixtures/jira-dc-search-page2.json");
    const TRANSITIONS: &str = include_str!("../tests/fixtures/jira-transitions.json");
    /// base64("dev@example.test:fake-token")
    const CLOUD_BASIC: &str = "authorization: Basic ZGV2QGV4YW1wbGUudGVzdDpmYWtlLXRva2Vu\r\n";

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

    // youtrack.rs ile aynı fake_api kalıbı: her yolun sıradaki yanıtı tüketilir, eşlenmeyen yol 404.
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
                        key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0, "istek gövdesi tamamlanmadı");
                    bytes.extend_from_slice(&buffer[..n]);
                }
                let mut first_line = headers.lines().next().unwrap().split_whitespace();
                let method = first_line.next().unwrap().to_owned();
                let url = reqwest::Url::parse(&format!("http://localhost{}", first_line.next().unwrap())).unwrap();
                let route = routes.iter().position(|(path, _, _)| *path == url.path());
                let (status, body) = route
                    .map(|i| {
                        let (_, status, body) = routes.remove(i);
                        (status, body)
                    })
                    .unwrap_or((404, "unexpected path".into()));
                captured.lock().unwrap().push(Request { method, url, headers, body: bytes[header_end..].to_vec() });
                let response = format!("HTTP/1.1 {} test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, body.len(), body);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        FakeApi { base, requests, task }
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().timeout(std::time::Duration::from_secs(5)).build().unwrap()
    }

    fn query(request: &Request) -> std::collections::HashMap<String, String> {
        request.url.query_pairs().into_owned().collect()
    }

    fn body(request: &Request) -> Value {
        serde_json::from_slice(&request.body).unwrap()
    }

    fn cloud<'a>(client: &'a reqwest::Client, base: &str) -> Jira<&'a reqwest::Client> {
        Jira::cloud(client, base, "dev@example.test", "fake-token".into())
    }

    fn ms(text: &str) -> i64 {
        parse_time(&json!(text))
    }

    #[test]
    fn jql_adds_project_filter_and_keeps_order_by() {
        let client = client();
        let jira = cloud(&client, "https://jira.test");
        assert_eq!(jira.jql(), DEFAULT_JQL);
        assert_eq!(
            cloud(&client, "https://jira.test").with_project("SHOP").jql(),
            "project = \"SHOP\" AND (assignee = currentUser() AND statusCategory != Done) ORDER BY updated ASC"
        );
        assert_eq!(
            cloud(&client, "https://jira.test").with_query("for: me").with_project("SHOP").with_query("  ").jql(),
            "project = \"SHOP\" AND (assignee = currentUser() AND statusCategory != Done) ORDER BY updated ASC",
            "YouTrack varsayılanı ve boş sorgu JQL'i bozmaz"
        );
        assert_eq!(
            cloud(&client, "https://jira.test").with_query("labels = slipway order by priority DESC").with_project("A\"B").jql(),
            "project = \"A\\\"B\" AND (labels = slipway) order by priority DESC"
        );
        assert_eq!(cloud(&client, "https://jira.test").with_query("ORDER BY created").with_project("X").jql(), "project = \"X\" ORDER BY created");
        assert_eq!(cloud(&client, "https://jira.test").with_query("sprint in openSprints()").jql(), "sprint in openSprints()");
    }

    #[test]
    fn issue_keys_follow_jira_format() {
        for key in ["SHOP-12", "A1-1", "MY_PROJ-42"] {
            assert!(valid_issue_id(key), "{key}");
        }
        for key in ["shop-1", "1AB-2", "SHOP-", "-1", "SHOP-1a", "SHOP-1-2", "../1", "SHOP 1", ""] {
            assert!(!valid_issue_id(key), "{key}");
        }
    }

    #[test]
    fn cloud_fixture_converts_every_field() {
        let page: Value = serde_json::from_str(CLOUD_PAGE_1).unwrap();
        let items: Vec<WorkItem> = page["issues"].as_array().unwrap().iter().filter_map(|i| work_item_from_value(i, "https://jira.test")).collect();
        assert_eq!(items.len(), 2);
        let first = &items[0];
        assert_eq!(first.id, "SHOP-12");
        assert_eq!(first.title, "Sepet boşken ödeme düğmesi gizlenir");
        assert_eq!(first.project, "SHOP");
        assert_eq!(first.kind, IssueKind::Bug);
        assert_eq!((first.state.as_str(), first.state_category), ("To Do", StateCategory::Open));
        assert_eq!(first.url, "https://jira.test/browse/SHOP-12");
        assert_eq!(first.updated_ms, 1795158930000);
        assert_eq!(
            first.description,
            "## Kabul ölçütü\n\nBoş sepette `Öde` düğmesi görünmez.\nAyrıntı: [tasarım](https://design.example/sepet)\n\n- masaüstü\n- mobil\n  - küçük ekran\n\n```ts\nif (cart.empty) hide();\n```\n\nPanel notu"
        );
        // Uygulama yorumu ve boş yorum atılır; eskiden yeniye sıralanır, Cloud'da görünen ad kullanılır.
        assert_eq!(
            first.comments.iter().map(|c| (c.author.as_str(), c.text.as_str())).collect::<Vec<_>>(),
            [("Fixture Author", "Kapsam yalnız web."), ("Fixture Reviewer", "Mobilde de **denensin**.")]
        );
        assert_eq!(first.comments[0].created, ms("2026-11-19T09:00:00.000+0300"));
        // Bitmiş engel, "blocks" yönü ve "is depended on by" sayılmaz.
        assert_eq!(first.open_dependencies, ["SHOP-3", "SHOP-5"]);
        let second = &items[1];
        assert_eq!(second.kind, IssueKind::Feature, "Story → Feature");
        assert_eq!(second.state_category, StateCategory::Review);
        assert_eq!(second.description, "");
        assert_eq!(crate::model::Issue::from(second.clone()).kind, "Feature");
    }

    #[test]
    fn kind_and_category_mapping() {
        for (name, kind) in [
            ("Bug", IssueKind::Bug),
            ("Story", IssueKind::Feature),
            ("New Feature", IssueKind::Feature),
            ("Task", IssueKind::Task),
            ("Sub-task", IssueKind::Task),
            ("Epic", IssueKind::Other("Epic".into())),
        ] {
            assert_eq!(issue_kind(name), kind);
        }
        for (key, name, category) in [
            ("new", "Backlog", StateCategory::Open),
            ("indeterminate", "In Progress", StateCategory::InProgress),
            ("indeterminate", "Code Review", StateCategory::Review),
            ("indeterminate", "QA", StateCategory::Review),
            ("done", "Closed", StateCategory::Done),
            ("undefined", "?", StateCategory::Other),
        ] {
            assert_eq!(state_category(key, name), category, "{name}");
        }
    }

    #[test]
    fn comments_keep_last_twenty() {
        let raw: Vec<Value> = (0..25)
            .map(|i| json!({"author":{"name":"dev"},"created":format!("2026-11-01T10:{i:02}:00.000+0000"),"body":format!("not {i}")}))
            .collect();
        let comments = issue_comments(&Value::Array(raw));
        assert_eq!(comments.len(), 20);
        assert_eq!(comments[0].text, "not 5");
        assert_eq!(comments[19].text, "not 24");
    }

    #[tokio::test]
    async fn cloud_search_uses_v3_jql_endpoint_token_paging_and_basic_auth() {
        let api = fake_api(vec![
            ("/jira/rest/api/3/search/jql", 200, CLOUD_PAGE_1.into()),
            ("/jira/rest/api/3/search/jql", 200, CLOUD_PAGE_2.into()),
        ])
        .await;
        let client = client();
        let jira = cloud(&client, &format!("{}/jira/", api.base)).with_project("SHOP");
        let items = jira.assigned_open().await.unwrap();
        assert_eq!(items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["SHOP-12", "SHOP-13", "SHOP-14"], "geçersiz anahtar atılır");
        assert_eq!(items[2].kind, IssueKind::Task);
        assert_eq!(items[2].state_category, StateCategory::InProgress);
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request.method, "GET");
            assert!(request.headers.contains(CLOUD_BASIC), "{}", request.headers);
            assert_eq!(query(request)["jql"], jira.jql());
            assert_eq!(query(request)["fields"], ISSUE_FIELDS);
            assert_eq!(query(request)["maxResults"], "100");
            assert!(!query(request).contains_key("startAt"));
        }
        assert!(!query(&requests[0]).contains_key("nextPageToken"));
        assert_eq!(query(&requests[1])["nextPageToken"], "sayfa-2");
    }

    #[tokio::test]
    async fn cloud_paging_stops_on_is_last_even_with_token() {
        let page = json!({"issues":[{"key":"SHOP-1","fields":{}}],"nextPageToken":"x","isLast":true}).to_string();
        let api = fake_api(vec![("/rest/api/3/search/jql", 200, page)]).await;
        let client = client();
        assert_eq!(cloud(&client, &api.base).assigned_open().await.unwrap().len(), 1);
        assert_eq!(api.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn search_stops_at_500_issues() {
        let issues: Vec<Value> = (1..=100).map(|i| json!({"key":format!("SHOP-{i}"),"fields":{}})).collect();
        let page = json!({"issues":issues,"nextPageToken":"devam","isLast":false}).to_string();
        let api = fake_api(vec![("/rest/api/3/search/jql", 200, page); 6]).await;
        let client = client();
        assert_eq!(cloud(&client, &api.base).assigned_open().await.unwrap().len(), 500);
        assert_eq!(api.requests.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn data_center_search_uses_v2_start_at_paging_and_bearer() {
        let api = fake_api(vec![
            ("/rest/api/2/search", 200, DC_PAGE_1.into()),
            ("/rest/api/2/search", 200, DC_PAGE_2.into()),
        ])
        .await;
        let client = client();
        let jira = Jira::data_center(&client, &api.base, "pat-token".into()).with_project("OPS").with_query("assignee = currentUser()");
        assert_eq!(jira.kind(), TrackerKind::JiraDc);
        let items = jira.assigned_open().await.unwrap();
        assert_eq!(items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["OPS-7", "OPS-8", "OPS-9"]);
        // DC: açıklama düz metin, yorum yazarı oturum adı, GitLab entegrasyonu yorumu atılır.
        assert_eq!(items[0].description, "Düz metin açıklama\nikinci satır");
        assert_eq!(items[0].comments.iter().map(|c| (c.author.as_str(), c.text.as_str())).collect::<Vec<_>>(), [("fixture.dev", "DC yorumu")]);
        assert_eq!(items[0].open_dependencies, ["OPS-2"]);
        assert_eq!(items[0].kind, IssueKind::Task);
        assert_eq!(items[0].url, format!("{}/browse/OPS-7", api.base));
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests.iter().map(|r| query(r)["startAt"].clone()).collect::<Vec<_>>(), ["0", "2"]);
        for request in requests.iter() {
            assert!(request.headers.to_lowercase().contains("authorization: bearer pat-token\r\n"));
            assert_eq!(query(request)["jql"], "project = \"OPS\" AND (assignee = currentUser())");
            assert!(!query(request).contains_key("nextPageToken"));
        }
    }

    #[test]
    fn transition_lookup_prefers_status_name_then_transition_name_then_category() {
        let transitions: Value = serde_json::from_str(TRANSITIONS).unwrap();
        let transitions = transitions["transitions"].as_array().unwrap();
        for (target, id) in [
            ("In Review", Some("21")),
            ("in progress", Some("11")),
            ("İncelemeye gönder", Some("21")),
            ("Done", Some("31")),
            ("Resolved", Some("31")),
            ("Open", Some("41")),
            ("Testing", None),
            ("", None),
        ] {
            assert_eq!(find_transition(transitions, target).as_deref(), id, "{target}");
        }
        assert_eq!(find_transition(&[json!({"id":7,"to":{"name":"Done"}})], "Done").as_deref(), Some("7"));
    }

    #[tokio::test]
    async fn set_state_reads_transitions_and_posts_the_matching_one() {
        let api = fake_api(vec![
            ("/rest/api/3/issue/SHOP-12/transitions", 200, TRANSITIONS.into()),
            ("/rest/api/3/issue/SHOP-12/transitions", 204, String::new()),
        ])
        .await;
        let client = client();
        cloud(&client, &api.base).set_state("SHOP-12", "In Review").await.unwrap();
        let requests = api.requests.lock().unwrap();
        assert_eq!(requests.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(), ["GET", "POST"]);
        assert_eq!(body(&requests[1]), json!({"transition":{"id":"21"}}));
    }

    #[tokio::test]
    async fn set_state_without_transition_is_ok_when_already_there_and_clear_error_otherwise() {
        let api = fake_api(vec![
            ("/rest/api/3/issue/SHOP-12/transitions", 200, TRANSITIONS.into()),
            ("/rest/api/3/issue/SHOP-12", 200, r#"{"key":"SHOP-12","fields":{"status":{"name":"Testing"}}}"#.into()),
            ("/rest/api/3/issue/SHOP-12/transitions", 200, TRANSITIONS.into()),
            ("/rest/api/3/issue/SHOP-12", 200, r#"{"key":"SHOP-12","fields":{"status":{"name":"To Do"}}}"#.into()),
        ])
        .await;
        let client = client();
        let jira = cloud(&client, &api.base);
        jira.set_state("SHOP-12", "Testing").await.unwrap();
        let error = jira.set_state("SHOP-12", "Testing").await.unwrap_err();
        assert_eq!(error.kind, TrackerErrorKind::Fatal);
        assert_eq!(
            error.message,
            "Jira: SHOP-12 işini \"Testing\" durumuna alan geçiş yok (şu an: To Do; olası: In Progress, In Review, Closed, Backlog)."
        );
        assert!(api.requests.lock().unwrap().iter().all(|r| r.method == "GET"), "eşleşme yoksa POST atılmaz");
    }

    #[test]
    fn markdown_becomes_adf_document() {
        let markdown = "## Ölçüm\nSonuç **başarılı**: `cargo test` geçti.\nAyrıntı [MR !12](https://git.example/mr/12) ve https://ci.example/p/3.\n\n- birinci\n- ikinci `kod`\n\n1. adım\n2. adım\n\n```rust\nfn main() {}\n```\n| tablo | düz kalır |\n~~çizik~~ [eksik";
        assert_eq!(
            markdown_to_adf(markdown),
            json!({"type":"doc","version":1,"content":[
                {"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Ölçüm"}]},
                {"type":"paragraph","content":[
                    {"type":"text","text":"Sonuç "},
                    {"type":"text","text":"başarılı","marks":[{"type":"strong"}]},
                    {"type":"text","text":": "},
                    {"type":"text","text":"cargo test","marks":[{"type":"code"}]},
                    {"type":"text","text":" geçti."},
                    {"type":"hardBreak"},
                    {"type":"text","text":"Ayrıntı "},
                    {"type":"text","text":"MR !12","marks":[{"type":"link","attrs":{"href":"https://git.example/mr/12"}}]},
                    {"type":"text","text":" ve "},
                    {"type":"text","text":"https://ci.example/p/3","marks":[{"type":"link","attrs":{"href":"https://ci.example/p/3"}}]},
                    {"type":"text","text":"."}
                ]},
                {"type":"bulletList","content":[
                    {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"birinci"}]}]},
                    {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"ikinci "},{"type":"text","text":"kod","marks":[{"type":"code"}]}]}]}
                ]},
                {"type":"orderedList","content":[
                    {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"adım"}]}]},
                    {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"adım"}]}]}
                ]},
                {"type":"codeBlock","attrs":{"language":"rust"},"content":[{"type":"text","text":"fn main() {}"}]},
                {"type":"paragraph","content":[
                    {"type":"text","text":"| tablo | düz kalır |"},
                    {"type":"hardBreak"},
                    {"type":"text","text":"~~çizik~~ [eksik"}
                ]}
            ]})
        );
        assert_eq!(markdown_to_adf(""), json!({"type":"doc","version":1,"content":[{"type":"paragraph","content":[]}]}));
        assert_eq!(
            markdown_to_adf("```\nkapanmayan"),
            json!({"type":"doc","version":1,"content":[{"type":"codeBlock","content":[{"type":"text","text":"kapanmayan"}]}]})
        );
        // Liste bitince gelen düz satır yeni paragraftır.
        assert_eq!(markdown_to_adf("- a\nsonra")["content"][1], json!({"type":"paragraph","content":[{"type":"text","text":"sonra"}]}));
    }

    #[test]
    fn markdown_becomes_wiki_for_data_center() {
        assert_eq!(
            markdown_to_wiki("## Ölçüm\n**sonuç**: `ok` [MR](https://git.example/1) https://ci.example\n- a\n  - b\n1. c\n```sh\nls **x**\n```"),
            "h2. Ölçüm\n*sonuç*: {{ok}} [MR|https://git.example/1] https://ci.example\n* a\n** b\n# c\n{code:sh}\nls **x**\n{code}"
        );
    }

    #[tokio::test]
    async fn comment_body_is_adf_on_cloud_and_wiki_on_data_center() {
        let api = fake_api(vec![
            ("/rest/api/3/issue/SHOP-1/comment", 201, r#"{"id":"1"}"#.into()),
            ("/rest/api/2/issue/OPS-1/comment", 201, r#"{"id":"2"}"#.into()),
        ])
        .await;
        let client = client();
        let markdown = "Merge request açıldı: https://git.example/mr/5";
        cloud(&client, &api.base).comment("SHOP-1", markdown).await.unwrap();
        Jira::data_center(&client, &api.base, "pat".into()).comment("OPS-1", markdown).await.unwrap();
        let requests = api.requests.lock().unwrap();
        assert!(requests.iter().all(|r| r.method == "POST"));
        assert_eq!(body(&requests[0]), json!({"body": markdown_to_adf(markdown)}));
        assert_eq!(body(&requests[1]), json!({"body": markdown}));
    }

    #[tokio::test]
    async fn http_errors_are_classified_for_every_operation() {
        for (status, kind) in [
            (401, TrackerErrorKind::PermissionDenied),
            (403, TrackerErrorKind::PermissionDenied),
            (404, TrackerErrorKind::NotFound),
            (429, TrackerErrorKind::Transient),
            (503, TrackerErrorKind::Transient),
            (400, TrackerErrorKind::Fatal),
        ] {
            let error_body = r#"{"errorMessages":["Issue does not exist or you do not have permission to see it."],"errors":{}}"#.to_string();
            for flavor in [Flavor::Cloud, Flavor::DataCenter] {
                let (search, issue, transitions, comment) = match flavor {
                    Flavor::Cloud => ("/rest/api/3/search/jql", "/rest/api/3/issue/SHOP-1", "/rest/api/3/issue/SHOP-1/transitions", "/rest/api/3/issue/SHOP-1/comment"),
                    Flavor::DataCenter => ("/rest/api/2/search", "/rest/api/2/issue/SHOP-1", "/rest/api/2/issue/SHOP-1/transitions", "/rest/api/2/issue/SHOP-1/comment"),
                };
                let api = fake_api(vec![
                    (search, status, error_body.clone()),
                    (issue, status, error_body.clone()),
                    (transitions, status, error_body.clone()),
                    (comment, status, error_body.clone()),
                ])
                .await;
                let client = client();
                let jira = match flavor {
                    Flavor::Cloud => cloud(&client, &api.base),
                    Flavor::DataCenter => Jira::data_center(&client, &api.base, "pat".into()),
                };
                let errors = [
                    jira.assigned_open().await.unwrap_err(),
                    jira.get("SHOP-1").await.unwrap_err(),
                    jira.set_state("SHOP-1", "Done").await.unwrap_err(),
                    jira.comment("SHOP-1", "not").await.unwrap_err(),
                ];
                let code = reqwest::StatusCode::from_u16(status).unwrap();
                for error in &errors {
                    assert_eq!(error.kind, kind, "{flavor:?} {error}");
                    assert_eq!(error.message, format!("Jira HTTP {code}: Issue does not exist or you do not have permission to see it."));
                }
            }
        }
        // JSON olmayan gövde kırpılır; boş gövdede yalnız durum.
        assert_eq!(error_detail(&"x".repeat(300)).len(), 200);
        assert_eq!(error_detail(r#"{"errorMessages":[],"errors":{"comment":"Gövde boş"}}"#), "comment: Gövde boş");
    }

    #[tokio::test]
    async fn invalid_keys_never_reach_the_server_and_bad_json_is_fatal() {
        let api = fake_api(vec![("/rest/api/3/search/jql", 200, "<html>".into())]).await;
        let client = client();
        let jira = cloud(&client, &api.base);
        assert_eq!(jira.assigned_open().await.unwrap_err().kind, TrackerErrorKind::Fatal);
        assert_eq!(jira.get("../x").await.unwrap_err().kind, TrackerErrorKind::Fatal);
        assert_eq!(jira.comment("a-1", "x").await.unwrap_err().kind, TrackerErrorKind::Fatal);
        assert_eq!(api.requests.lock().unwrap().len(), 1);
        assert_eq!(jira.issue_url("SHOP-1"), format!("{}/browse/SHOP-1", api.base));
        assert_eq!(jira.kind(), TrackerKind::JiraCloud);
    }

    #[tokio::test]
    async fn probe_checks_identity_search_and_fields() {
        let api = fake_api(vec![
            ("/rest/api/3/myself", 200, r#"{"accountId":"acc-1","displayName":"Fixture Dev"}"#.into()),
            ("/rest/api/3/search/jql", 200, r#"{"issues":[{"key":"SHOP-12","fields":{"summary":"x","status":{"name":"To Do"},"issuetype":{"name":"Bug"}}}],"isLast":true}"#.into()),
        ])
        .await;
        let client = client();
        let checks = cloud(&client, &api.base).with_project("SHOP").probe().await;
        assert_eq!(
            serde_json::to_value(checks).unwrap(),
            json!([
                {"name":"Jira API","ok":true,"detail":"Giriş yapıldı: Fixture Dev"},
                {"name":"Jira arama","ok":true,"detail":"JQL çalışıyor"},
                {"name":"Jira alanları","ok":true,"detail":"SHOP-12 · durum ve iş tipi okunuyor"}
            ])
        );
        let requests = api.requests.lock().unwrap();
        assert_eq!(query(&requests[1])["maxResults"], "1");
        assert_eq!(query(&requests[1])["fields"], PROBE_FIELDS);
    }

    #[tokio::test]
    async fn probe_reports_denied_identity_empty_search_and_missing_fields() {
        let api = fake_api(vec![("/rest/api/2/myself", 401, "".into())]).await;
        let client = client();
        let checks = Jira::data_center(&client, &api.base, "pat".into()).probe().await;
        assert_eq!(checks.len(), 1);
        assert!(!checks[0].ok);
        assert_eq!(checks[0].detail, "Jira HTTP 401 Unauthorized");

        let api = fake_api(vec![
            ("/rest/api/2/myself", 200, r#"{"name":"fixture.dev"}"#.into()),
            ("/rest/api/2/search", 200, r#"{"startAt":0,"total":0,"issues":[]}"#.into()),
        ])
        .await;
        let checks = Jira::data_center(&client, &api.base, "pat".into()).probe().await;
        assert_eq!(checks.len(), 2);
        assert_eq!((checks[1].ok, checks[1].detail.as_str()), (true, "JQL çalışıyor · atanmış açık iş yok"));

        let api = fake_api(vec![
            ("/rest/api/2/myself", 200, r#"{"name":"fixture.dev"}"#.into()),
            ("/rest/api/2/search", 200, r#"{"issues":[{"key":"OPS-1","fields":{}}]}"#.into()),
        ])
        .await;
        let checks = Jira::data_center(&client, &api.base, "pat".into()).probe().await;
        assert_eq!((checks[2].ok, checks[2].detail.as_str()), (false, "Durum ya da iş tipi alanı görünmüyor"));
    }
}
