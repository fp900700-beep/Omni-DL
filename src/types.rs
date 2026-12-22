//! Core domain types, protocol detection, rate limiter, and progress reporting.

use crate::json::Json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Http,
    Https,
    Ftp,
    Ftps,
    Sftp,
    Magnet,
    Torrent,
    Metalink,
    Hls,
    Unknown,
}

impl Protocol {
    pub fn detect(source: &str) -> Self {
        let s = source.trim();
        let lower = s.to_ascii_lowercase();
        let path_part = lower.split(['?', '#']).next().unwrap_or(&lower);

        if lower.starts_with("magnet:?") {
            Protocol::Magnet
        } else if path_part.ends_with(".torrent") {
            Protocol::Torrent
        } else if path_part.ends_with(".metalink") || path_part.ends_with(".meta4") {
            Protocol::Metalink
        } else if path_part.ends_with(".m3u8") {
            Protocol::Hls
        } else if lower.starts_with("http://") {
            Protocol::Http
        } else if lower.starts_with("https://") {
            Protocol::Https
        } else if lower.starts_with("ftp://") {
            Protocol::Ftp
        } else if lower.starts_with("ftps://") {
            Protocol::Ftps
        } else if lower.starts_with("sftp://") {
            Protocol::Sftp
        } else {
            Protocol::Unknown
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Protocol::Http => "HTTP",
            Protocol::Https => "HTTPS",
            Protocol::Ftp => "FTP",
            Protocol::Ftps => "FTPS",
            Protocol::Sftp => "SFTP",
            Protocol::Magnet => "MAGNET",
            Protocol::Torrent => "TORRENT",
            Protocol::Metalink => "METALINK",
            Protocol::Hls => "HLS",
            Protocol::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Running,
    Paused,
    Completed,
    Failed,
    Canceled,
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskStatus::Running => "running",
            TaskStatus::Paused => "paused",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
            TaskStatus::Canceled => "canceled",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub out_dir: PathBuf,
    pub file_name: Option<String>,
    pub connections: usize,
    pub max_bytes_per_sec: u64, // 0 = unlimited
    pub user_agent: String,
    pub headers: Vec<(String, String)>,
    pub verify_hash: bool,
    pub remux_mp4: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            out_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            file_name: None,
            connections: 8,
            max_bytes_per_sec: 0,
            user_agent: format!("omni-dl/{}", env!("CARGO_PKG_VERSION")),
            headers: Vec::new(),
            verify_hash: true,
            remux_mp4: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    pub id: u64,
    pub source: String,
    pub protocol: Protocol,
    pub file_name: String,
    pub save_path: String,
    pub status: TaskStatus,
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: u64,
    pub connections: usize,
    pub message: String,
    pub error: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl TaskSnapshot {
    pub fn to_json(&self) -> Json {
        let mut m = BTreeMap::new();
        m.insert("id".into(), Json::Number(self.id as f64));
        m.insert("source".into(), Json::String(self.source.clone()));
        m.insert("protocol".into(), Json::String(self.protocol.as_str().into()));
        m.insert("file_name".into(), Json::String(self.file_name.clone()));
        m.insert("save_path".into(), Json::String(self.save_path.clone()));
        m.insert("status".into(), Json::String(self.status.as_str().into()));
        m.insert("downloaded".into(), Json::Number(self.downloaded as f64));
        m.insert("total".into(), Json::Number(self.total as f64));
        m.insert("speed_bps".into(), Json::Number(self.speed_bps as f64));
        m.insert("connections".into(), Json::Number(self.connections as f64));
        m.insert("message".into(), Json::String(self.message.clone()));
        m.insert(
            "error".into(),
            match &self.error {
                Some(e) => Json::String(e.clone()),
                None => Json::Null,
            },
        );
        m.insert("created_at".into(), Json::Number(self.created_at as f64));
        m.insert("updated_at".into(), Json::Number(self.updated_at as f64));
        Json::Object(m)
    }
}

/// Shared cancellation, pause, progress, and speed-limit controller for a task.
pub struct TaskControl {
    pub paused: AtomicBool,
    pub canceled: AtomicBool,
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
    pub speed_bps: AtomicU64,
    pub max_bytes_per_sec: AtomicU64,
    pub message: Mutex<String>,
    pub file_name: Mutex<String>,
    pub save_path: Mutex<String>,
    speed_window: Mutex<(Instant, u64)>,
    limiter: TokenBucket,
}

impl TaskControl {
    pub fn new(max_bytes_per_sec: u64) -> Arc<Self> {
        Arc::new(Self {
            paused: AtomicBool::new(false),
            canceled: AtomicBool::new(false),
            downloaded: AtomicU64::new(0),
            total: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            max_bytes_per_sec: AtomicU64::new(max_bytes_per_sec),
            message: Mutex::new("准备就绪".to_string()),
            file_name: Mutex::new(String::new()),
            save_path: Mutex::new(String::new()),
            speed_window: Mutex::new((Instant::now(), 0)),
            limiter: TokenBucket::new(max_bytes_per_sec),
        })
    }

    pub fn is_interrupted(&self) -> bool {
        self.paused.load(Ordering::Relaxed) || self.canceled.load(Ordering::Relaxed)
    }

    pub fn set_message(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.message.lock() {
            *g = msg.into();
        }
    }

    pub fn set_output(&self, name: &str, path: &str) {
        if let Ok(mut g) = self.file_name.lock() {
            *g = name.to_string();
        }
        if let Ok(mut g) = self.save_path.lock() {
            *g = path.to_string();
        }
    }

    pub fn set_rate_limit(&self, bps: u64) {
        self.max_bytes_per_sec.store(bps, Ordering::Relaxed);
        self.limiter.set_rate(bps);
    }

    pub fn record_bytes(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.downloaded.fetch_add(n, Ordering::Relaxed);
        if let Ok(mut win) = self.speed_window.lock() {
            win.1 += n;
            let elapsed = win.0.elapsed();
            if elapsed >= Duration::from_millis(250) {
                let bps = (win.1 as f64 / elapsed.as_secs_f64()) as u64;
                self.speed_bps.store(bps, Ordering::Relaxed);
                win.0 = Instant::now();
                win.1 = 0;
            }
        }
        self.limiter.consume(n, self);
    }
}

/// Simple thread-safe token bucket limiter supporting dynamic rate changes.
pub struct TokenBucket {
    state: Mutex<BucketState>,
}

struct BucketState {
    rate_bps: u64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate_bps: u64) -> Self {
        Self {
            state: Mutex::new(BucketState {
                rate_bps,
                tokens: rate_bps as f64,
                last: Instant::now(),
            }),
        }
    }

    pub fn set_rate(&self, rate_bps: u64) {
        if let Ok(mut s) = self.state.lock() {
            s.rate_bps = rate_bps;
            s.tokens = rate_bps as f64;
            s.last = Instant::now();
        }
    }

    pub fn consume(&self, bytes: u64, ctrl: &TaskControl) {
        loop {
            if ctrl.is_interrupted() {
                return;
            }
            let sleep_dur = {
                let Ok(mut s) = self.state.lock() else {
                    return;
                };
                if s.rate_bps == 0 {
                    return;
                }
                let now = Instant::now();
                let dt = now.duration_since(s.last).as_secs_f64();
                s.last = now;
                let max_burst = (s.rate_bps as f64).max(32768.0);
                s.tokens = (s.tokens + dt * s.rate_bps as f64).min(max_burst);
                if s.tokens >= bytes as f64 {
                    s.tokens -= bytes as f64;
                    return;
                }
                let needed = bytes as f64 - s.tokens;
                Duration::from_secs_f64((needed / s.rate_bps as f64).min(0.25))
            };
            thread::sleep(sleep_dur);
        }
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.2} {}", val, UNITS[idx])
    }
}

/// Checks if an external CLI helper exists on PATH.
pub fn which_tool(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let candidates = vec![format!("{}.exe", name), name.to_string()];
    #[cfg(not(windows))]
    let candidates = vec![name.to_string()];

    for dir in std::env::split_paths(&paths) {
        for cand in &candidates {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}
