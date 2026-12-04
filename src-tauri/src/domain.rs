//! Sağlayıcıdan bağımsız iş, değişiklik isteği, CI ve erişim sonuçları.
//! HTTP/JSON şeması burada yer almaz; kalıcı state.json modeli model.rs'tedir.

pub use crate::model::IssueComment;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueKind {
    Bug,
    Feature,
    Task,
    Other(String),
}

impl IssueKind {
    pub fn label(&self) -> &str {
        match self {
            Self::Bug => "Bug",
            Self::Feature => "Feature",
            Self::Task => "Task",
            Self::Other(label) => label,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateCategory {
    Open,
    InProgress,
    Review,
    Done,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkItem {
    pub id: String,
    pub title: String,
    pub description: String,
    /// Sağlayıcının proje anahtarı; mevcut arayüzün proje eşlemesi için kayıpsız tutulur.
    pub project: String,
    pub kind: IssueKind,
    pub state: String,
    pub state_category: StateCategory,
    pub url: String,
    pub updated_ms: i64,
    pub comments: Vec<IssueComment>,
    pub open_dependencies: Vec<String>,
}

impl From<WorkItem> for crate::model::Issue {
    fn from(item: WorkItem) -> Self {
        Self {
            id: item.id,
            summary: item.title,
            description: item.description,
            project: item.project,
            kind: item.kind.label().to_owned(),
            state: item.state,
            url: item.url,
            updated: item.updated_ms,
            comments: item.comments,
            open_dependencies: item.open_dependencies,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackerErrorKind {
    Transient,
    PermissionDenied,
    NotFound,
    Fatal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackerError {
    pub kind: TrackerErrorKind,
    pub message: String,
}

impl std::fmt::Display for TrackerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for TrackerError {}
impl From<TrackerError> for String {
    fn from(error: TrackerError) -> Self {
        error.message
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrState {
    Open,
    Locked,
    Merged,
    Closed,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mergeable {
    Clean,
    Conflict,
    NeedsRebase,
    Checking,
    Blocked(String),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRequest {
    pub number: u64,
    pub url: String,
    pub state: CrState,
    pub head_sha: Option<String>,
    /// Sağlayıcının diff hesaplamasında gördüğü baş; push sonrası head_sha'dan farklı olabilir.
    pub diff_head_sha: Option<String>,
    pub source_branch: String,
    pub target_branch: String,
    pub title: String,
    pub description: String,
    pub mergeable: Mergeable,
    /// Hesaplama sürerken önceki çatışma bilgisi hâlâ bildirilebilir.
    pub has_conflicts: bool,
    pub head_check: Option<CheckRun>,
    /// Eksik kimlikli özet yanıtlarında da durum ve commit bilgisi kullanılabilir.
    pub head_status: Option<CiStatus>,
    pub head_check_sha: String,
    pub merge_detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CiStatus {
    Created,
    WaitingForResource,
    Preparing,
    Pending,
    Scheduled,
    Running,
    Success,
    Failed,
    Canceled,
    Canceling,
    Skipped,
    Manual,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRun {
    // Mevcut state.json kimlikleri sayısal; bu aşamada aynı kimlik uzayı korunur.
    pub id: u64,
    pub sha: Option<String>,
    pub status: CiStatus,
    pub web_url: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Script,
    Infra,
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedCheck {
    pub id: u64,
    pub name: String,
    pub stage: String,
    pub allow_failure: bool,
    pub web_url: String,
    pub failure: FailureKind,
    /// Kalıcı eski kayıt ve kullanıcıya gösterilen ayrıntı için kayıpsız tanı metni.
    pub failure_detail: String,
}

/// Liste uç noktaları başarısızların yanında süren ve bitmiş job'ları da döndürür.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckJob {
    pub id: u64,
    pub name: Option<String>,
    pub stage: String,
    pub allow_failure: bool,
    pub web_url: String,
    pub status: CiStatus,
    pub failure: FailureKind,
    pub failure_detail: String,
}

impl From<&CheckJob> for FailedCheck {
    fn from(job: &CheckJob) -> Self {
        Self {
            id: job.id,
            name: job.name.clone().unwrap_or_default(),
            stage: job.stage.clone(),
            allow_failure: job.allow_failure,
            web_url: job.web_url.clone(),
            failure: job.failure.clone(),
            failure_detail: job.failure_detail.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostErrorKind {
    Transient,
    PermissionDenied,
    NotFound,
    Fatal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError {
    pub kind: HostErrorKind,
    pub message: String,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for HostError {}
impl From<HostError> for String {
    fn from(error: HostError) -> Self {
        error.message
    }
}

#[derive(Clone, Debug)]
pub struct ChangeLink {
    pub number: u64,
    pub url: String,
    pub state: CrState,
    pub check_status: Option<CiStatus>,
    pub mergeable: Option<Mergeable>,
    /// Görünümdeki mevcut ayrıntı metnini kayıpsız tutar.
    pub merge_detail: Option<String>,
    pub primary: bool,
}

#[derive(Debug)]
pub enum CheckCreateError {
    /// Yetki reddi: HTTP durum kodu ve sağlayıcının tanı metni.
    NoPermission {
        status: u16,
        body: String,
    },
    Other(HostError),
}

impl std::fmt::Display for CheckCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPermission { status, body } => {
                write!(f, "Pipeline başlatılamadı: HTTP {} {}", status, body)
            }
            Self::Other(error) => std::fmt::Display::fmt(error, f),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobRetry {
    /// Sağlayıcı kabul etti; yanıttaki yeni job kimliği.
    Retried { old: u64, new: u64 },
    /// Token yeniden koşturma yetkisine sahip değil: diğer job'lar da denenmez.
    NoPermission { old: u64, error: String },
    /// Sağlayıcı kesin reddetti (yetki hatası dışındaki 4xx): koşu olmadı.
    Rejected { old: u64, error: String },
    /// Sonuç belirsiz (bağlantı, zaman aşımı, 5xx, okunamayan yanıt): koşu olmuş olabilir.
    Unknown { old: u64, error: String },
}

#[derive(Clone, Debug)]
pub struct RetryAttempt {
    pub attempt: JobRetry,
    /// Sağlayıcının bildirdiği yetki eksikliği sonraki denemelerde de geçerli.
    pub permission_sticky: bool,
}
