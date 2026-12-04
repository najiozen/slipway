//! Sağlayıcıdan bağımsız koşu, oturum ve sonuç sözleşmesi.
use serde_json::Value;
use tokio::time::Duration;

pub enum SessionMode { New(String), Resume(String) }

#[derive(Clone, Copy, PartialEq)]
pub enum ToolProfile { Coding, ReadOnly }

pub struct AgentRun {
    pub label: String,
    pub issue_id: String,
    pub prompt: String,
    pub session: SessionMode,
    pub max_turns: u32,
    pub timeout: Duration,
    pub tools: ToolProfile,
    pub schema: Option<&'static str>,
}

#[derive(Default, Debug, Clone)]
pub struct AgentOutcome {
    pub session_id: Option<String>,
    pub structured: Option<Value>,
    pub text: String,
    pub is_error: bool,
    pub subtype: String,
    pub num_turns: u64,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, PartialEq)]
pub enum ErrorKind { UsageLimit, Other }

/// Bir CLI'nin Slipway akışına göre yetenekleri. Yürütücü ve kayıt bunlara bakarak turu yönlendirir.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AgentCapabilities {
    /// Dosya yazamayan ve komut çalıştıramayan güvenilir bir kip var mı (inceleme, öneri, doğrulama turları).
    pub read_only_mode: bool,
    /// CLI JSON şemasını kendisi zorluyor mu; yoksa rapor son mesajdaki çitli JSON'dan okunur.
    pub schema_enforced: bool,
    /// Oturum sürdürme (resume) destekleniyor mu.
    pub resume: bool,
    /// USD maliyeti bildiriliyor mu.
    pub reports_cost: bool,
}

impl Default for AgentCapabilities {
    /// Claude ve Codex düzeyi; yeni CLI kendi eksiklerini açıkça yazar.
    fn default() -> Self { Self { read_only_mode: true, schema_enforced: true, resume: true, reports_cost: false } }
}
