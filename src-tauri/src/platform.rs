//! İşletim sistemine bağlı küçük yardımcılar: ev klasörü, PATH birleştirme, bash/sh/tar yolu, Colima, Claude kimlik
//! dosyası ve uyku engeli. macOS davranışı eskisiyle aynıdır; Windows ve Linux için karşılıkları buradadır.
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Kullanıcının ev klasörü: Unix'te `HOME`, Windows'ta `USERPROFILE` (yoksa `HOME`).
pub fn home_dir() -> Option<PathBuf> {
    let nonempty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
    let primary = if cfg!(windows) { nonempty("USERPROFILE") } else { None };
    primary.or_else(|| nonempty("HOME")).map(PathBuf::from)
}

/// `home_dir` metin olarak; yoksa boş.
pub fn home_string() -> String { home_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default() }

/// Çalıştırılabilir dosya adı: Windows'ta `.exe` eklenir.
pub fn exe(name: &str) -> String { if cfg!(windows) { format!("{}.exe", name) } else { name.to_string() } }

/// PATH ayırıcısı: Windows'ta `;`, diğerlerinde `:`.
pub const PATH_SEP: char = if cfg!(windows) { ';' } else { ':' };

/// PATH dizisini parçalara ayırır (boş parçalar korunur, sıra değişmez).
pub fn split_path_list(value: &str) -> Vec<String> { value.split(PATH_SEP).map(str::to_string).collect() }

/// İşin PATH'i: Node klasörü başa (varsa), ardından mevcut PATH, sonra yoksa eklenen ek klasörler.
pub fn compose_path(original: &str, node: Option<&Path>, extras: &[PathBuf]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(node) = node { parts.push(node.to_string_lossy().to_string()); }
    parts.extend(split_path_list(original));
    for extra in extras {
        let extra = extra.to_string_lossy().to_string();
        if !parts.iter().any(|p| *p == extra) { parts.push(extra); }
    }
    parts.join(&PATH_SEP.to_string())
}

/// İşin PATH'ine sona eklenen klasörler. macOS: Homebrew (Apple Silicon ve Intel); Linux: /usr/local/bin; hepsinde
/// `~/.local/bin` (Claude Code'un yerel kurulumu).
pub fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") { dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from)); }
    if cfg!(target_os = "linux") { dirs.push(PathBuf::from("/usr/local/bin")); }
    if let Some(home) = home_dir() { dirs.push(home.join(".local").join("bin")); }
    dirs
}

/// Verilen PATH dizisinde adı geçen çalıştırılabilir dosyayı arar (Windows'ta `.exe` eklenir).
pub fn find_in_path(name: &str, path: &str) -> Option<PathBuf> {
    let file = exe(name);
    split_path_list(path).into_iter().filter(|d| !d.is_empty()).map(|d| PathBuf::from(d).join(&file)).find(|p| p.is_file())
}

// ── Kabuk ───────────────────────────────────────────────────────────────

/// Windows'ta Git Bash aday yolları: `SLIPWAY_BASH`, Git for Windows kurulum yerleri, sonra PATH'teki `bash.exe`
/// (System32'deki WSL köprüsü hariç: o Windows yollarını anlamaz).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn git_bash_candidates(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(explicit) = crate::rules::branded_var("BASH", env) { out.push(PathBuf::from(explicit.trim())); }
    for (key, rest) in [("ProgramFiles", "Git\\bin\\bash.exe"), ("ProgramW6432", "Git\\bin\\bash.exe"), ("ProgramFiles(x86)", "Git\\bin\\bash.exe"),
        ("LOCALAPPDATA", "Programs\\Git\\bin\\bash.exe")] {
        if let Some(base) = env(key).filter(|v| !v.is_empty()) { out.push(PathBuf::from(format!("{}\\{}", base.trim_end_matches('\\'), rest))); }
    }
    if let Some(path) = env("PATH") {
        for dir in path.split(';').filter(|d| !d.is_empty()) {
            if dir.to_ascii_lowercase().contains("\\windows\\system32") { continue; }
            out.push(PathBuf::from(format!("{}\\bash.exe", dir.trim_end_matches('\\'))));
        }
    }
    out
}

/// Kontrol betikleri ve benchmark için bash. Unix'te PATH'teki `bash`; Windows'ta bulunan Git Bash (yoksa `bash.exe`,
/// çalıştırılınca anlaşılır hata `require_bash` ile önceden verilir).
pub fn bash_program() -> PathBuf {
    #[cfg(windows)]
    { find_git_bash().unwrap_or_else(|| PathBuf::from("bash.exe")) }
    #[cfg(not(windows))]
    { PathBuf::from("bash") }
}

/// Yedek test komutu (`sh -c`) için kabuk. Windows'ta `sh` yok; Git Bash kullanılır.
pub fn sh_program() -> PathBuf {
    if cfg!(windows) { bash_program() } else { PathBuf::from("sh") }
}

#[cfg(windows)]
fn find_git_bash() -> Option<PathBuf> {
    git_bash_candidates(&|key| std::env::var(key).ok()).into_iter().find(|p| p.is_file())
}

/// Betikler bash ister. Windows'ta Git Bash yoksa kullanıcıya ne yapacağını söyleyen hata; diğerlerinde hep tamam.
pub fn require_bash() -> Result<(), String> {
    #[cfg(windows)]
    { if find_git_bash().is_none() { return Err(BASH_MISSING.into()); } }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
pub const BASH_MISSING: &str = "Git Bash (bash.exe) bulunamadı. Kontrol betikleri bash ister: Git for Windows kurun ya da SLIPWAY_BASH ile bash.exe yolunu verin.";

/// Arşiv aracı: macOS ve Linux'ta `/usr/bin/tar` varsa o, yoksa PATH'teki `tar` (Windows 10+ `tar.exe` ile gelir).
pub fn tar_program() -> PathBuf {
    let fixed = Path::new("/usr/bin/tar");
    if fixed.exists() { fixed.to_path_buf() } else { PathBuf::from(exe("tar")) }
}

// ── Docker / Colima ─────────────────────────────────────────────────────

/// Colima yalnız macOS'ta ve kuruluysa kullanılır (Homebrew yolları, sonra verilen PATH). Diğer sistemlerde `None`:
/// Slipway Docker'ı başlatmaya çalışmaz, yalnız erişilebilirliğini denetler.
pub fn colima_path(path: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") { return None; }
    ["/opt/homebrew/bin/colima", "/usr/local/bin/colima"].iter().map(PathBuf::from).find(|p| p.exists())
        .or_else(|| find_in_path("colima", path))
}

// ── Claude kimlik dosyası ───────────────────────────────────────────────

/// Claude Code'un kimlik dosyası: `<oturum klasörü>/.credentials.json` (oturum klasörü ayardaki `CLAUDE_CONFIG_DIR`
/// ya da `~/.claude`). Linux ve Windows'ta asıl yer budur; macOS'ta anahtar zinciri kayıt reddettiğinde yedek.
/// Kaynak: https://code.claude.com/docs/en/iam ("Credential management").
pub fn claude_credentials_file(config_dir: Option<&str>, home: &Path) -> PathBuf {
    match config_dir { Some(dir) => PathBuf::from(dir), None => home.join(".claude") }.join(".credentials.json")
}

// ── Uyku engeli ─────────────────────────────────────────────────────────

/// Arayüze giden platform bilgisi (uyku engeli bu sistemde var mı, hangi yolla).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlatformCapabilities {
    pub os: &'static str,
    pub sleep_inhibit: bool,
    /// `caffeinate`, `systemd-inhibit`, `SetThreadExecutionState` ya da boş.
    pub sleep_inhibit_method: &'static str,
    /// Docker kapalıysa Slipway Colima'yı başlatabilir mi (yalnız macOS + Colima kurulu).
    pub can_start_docker: bool,
    /// Kontrol betikleri için bash bulunuyor mu (Windows'ta Git Bash).
    pub bash: bool,
}

pub fn capabilities(path: &str) -> PlatformCapabilities {
    let method = sleep_inhibit_method(path);
    PlatformCapabilities {
        os: std::env::consts::OS,
        sleep_inhibit: !method.is_empty(),
        sleep_inhibit_method: method,
        can_start_docker: colima_path(path).is_some(),
        bash: require_bash().is_ok(),
    }
}

/// Bu sistemde uyku engeli yöntemi; desteklenmiyorsa boş.
pub fn sleep_inhibit_method(path: &str) -> &'static str {
    if cfg!(target_os = "macos") { return "caffeinate"; }
    if cfg!(windows) { return "SetThreadExecutionState"; }
    if cfg!(target_os = "linux") && find_in_path("systemd-inhibit", path).is_some() && find_in_path("tail", path).is_some() { return "systemd-inhibit"; }
    ""
}

/// Açık uyku engeli. Bırakılınca (`stop`) ya da Slipway kapanınca biter.
/// macOS: `caffeinate -i -w <uygulama pid>`; Linux: `systemd-inhibit --what=idle ... tail --pid=<uygulama pid> -f /dev/null`
/// (Slipway çökse de `tail` biter, kilit kalkar); Windows: ayrı bir iş parçacığı `SetThreadExecutionState` ile sistemi
/// uyanık tutar, bırakılınca bayrağı sıfırlar.
#[cfg_attr(windows, allow(dead_code))]
pub enum SleepGuard {
    Child(std::process::Child),
    #[cfg(windows)]
    Thread { stop: std::sync::mpsc::Sender<()>, handle: std::thread::JoinHandle<()> },
}

impl SleepGuard {
    pub fn start() -> Result<SleepGuard, String> {
        #[cfg(windows)]
        { win::start() }
        #[cfg(not(windows))]
        { start_unix() }
    }

    pub fn alive(&mut self) -> bool {
        match self {
            SleepGuard::Child(child) => matches!(child.try_wait(), Ok(None)),
            #[cfg(windows)]
            SleepGuard::Thread { handle, .. } => !handle.is_finished(),
        }
    }

    pub fn stop(self) {
        match self {
            SleepGuard::Child(mut child) => {
                if matches!(child.try_wait(), Ok(None)) { let _ = child.kill(); }
                let _ = child.wait();
            }
            #[cfg(windows)]
            SleepGuard::Thread { stop, handle } => { drop(stop); let _ = handle.join(); }
        }
    }
}

#[cfg(not(windows))]
fn start_unix() -> Result<SleepGuard, String> {
    use std::process::{Command, Stdio};
    let pid = std::process::id().to_string();
    if cfg!(target_os = "macos") {
        let binary = if Path::new("/usr/bin/caffeinate").exists() { "/usr/bin/caffeinate" } else { "caffeinate" };
        return Command::new(binary).args(["-i", "-w", &pid]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map(SleepGuard::Child).map_err(|e| e.to_string());
    }
    let path = std::env::var("PATH").unwrap_or_default();
    if sleep_inhibit_method(&path) != "systemd-inhibit" { return Err("Bu sistemde uyku engeli desteklenmiyor.".into()); }
    Command::new("systemd-inhibit")
        .args(["--what=idle", "--who=Slipway", "--why=Slipway akışta iş var", "--mode=block", "tail", &format!("--pid={}", pid), "-f", "/dev/null"])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().map(SleepGuard::Child).map_err(|e| e.to_string())
}

#[cfg(windows)]
mod win {
    use super::SleepGuard;
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    #[link(name = "kernel32")]
    extern "system" { fn SetThreadExecutionState(flags: u32) -> u32; }

    /// Bayrak iş parçacığına bağlıdır: iş parçacığı kanal kapanana kadar bekler, sonra bayrağı sıfırlayıp biter.
    pub(super) fn start() -> Result<SleepGuard, String> {
        let (stop, wait) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
        let handle = std::thread::Builder::new().name("slipway-uyku-engeli".into()).spawn(move || {
            // SAFETY: yalnız bayrak alan, belleğe dokunmayan Win32 çağrısı.
            let ok = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) } != 0;
            let _ = ready_tx.send(ok);
            if !ok { return; }
            let _ = wait.recv();
            unsafe { SetThreadExecutionState(ES_CONTINUOUS); }
        }).map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(true) => Ok(SleepGuard::Thread { stop, handle }),
            _ => { let _ = handle.join(); Err("SetThreadExecutionState başarısız".into()) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_path_keeps_order_and_skips_duplicates() {
        let s = PATH_SEP;
        let original = format!("/usr/bin{s}/bin");
        let out = compose_path(&original, Some(Path::new("/node/bin")), &[PathBuf::from("/bin"), PathBuf::from("/extra")]);
        assert_eq!(out, format!("/node/bin{s}/usr/bin{s}/bin{s}/extra"));
        assert_eq!(compose_path("", None, &[]), "");
    }

    #[test]
    fn git_bash_candidates_order_and_skip_wsl_bridge() {
        let env = |key: &str| -> Option<String> {
            match key {
                "SLIPWAY_BASH" => Some("D:\\tools\\bash.exe".into()),
                "ProgramFiles" => Some("C:\\Program Files".into()),
                "PATH" => Some("C:\\Windows\\System32;C:\\Git\\usr\\bin;".into()),
                _ => None,
            }
        };
        let list: Vec<String> = git_bash_candidates(&env).into_iter().map(|p| p.to_string_lossy().to_string()).collect();
        assert_eq!(list, vec!["D:\\tools\\bash.exe", "C:\\Program Files\\Git\\bin\\bash.exe", "C:\\Git\\usr\\bin\\bash.exe"]);
    }

    #[test]
    fn claude_credentials_file_follows_config_dir() {
        let home = Path::new("/h");
        assert_eq!(claude_credentials_file(None, home), Path::new("/h/.claude/.credentials.json"));
        assert_eq!(claude_credentials_file(Some("/c/acct"), home), Path::new("/c/acct/.credentials.json"));
    }

    #[test]
    fn capabilities_match_platform() {
        let caps = capabilities(&std::env::var("PATH").unwrap_or_default());
        assert_eq!(caps.os, std::env::consts::OS);
        if cfg!(target_os = "macos") { assert!(caps.sleep_inhibit && caps.sleep_inhibit_method == "caffeinate" && caps.bash); }
        if cfg!(windows) { assert_eq!(caps.sleep_inhibit_method, "SetThreadExecutionState"); assert!(!caps.can_start_docker); }
        if cfg!(target_os = "linux") { assert!(!caps.can_start_docker); }
        assert_eq!(caps.sleep_inhibit, !caps.sleep_inhibit_method.is_empty());
    }

    #[test]
    fn find_in_path_finds_files_only() {
        let dir = std::env::temp_dir().join(format!("slipway-platform-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(exe("aracim"))).unwrap();
        let path = dir.to_string_lossy().to_string();
        assert!(find_in_path("aracim", &path).is_none(), "klasör sayılmaz");
        std::fs::remove_dir_all(dir.join(exe("aracim"))).unwrap();
        std::fs::write(dir.join(exe("aracim")), "").unwrap();
        assert_eq!(find_in_path("aracim", &path), Some(dir.join(exe("aracim"))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
