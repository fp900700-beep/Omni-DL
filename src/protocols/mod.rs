pub mod ftp;
pub mod hls;
pub mod http;
pub mod metalink;
pub mod torrent;

use crate::types::{DownloadOptions, Protocol, TaskControl};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub file_name: String,
    pub save_path: PathBuf,
    pub bytes: u64,
    pub message: String,
}

pub fn dispatch(
    source: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    let proto = Protocol::detect(source);
    match proto {
        Protocol::Http | Protocol::Https => http::download(source, opts, ctrl),
        Protocol::Ftp => ftp::download_ftp(source, opts, ctrl),
        Protocol::Ftps => ftp::download_ftps(source, opts, ctrl),
        Protocol::Sftp => ftp::download_sftp(source, opts, ctrl),
        Protocol::Metalink => metalink::download(source, opts, ctrl),
        Protocol::Hls => hls::download(source, opts, ctrl),
        Protocol::Torrent => torrent::download_torrent(source, opts, ctrl),
        Protocol::Magnet => torrent::download_magnet(source, opts, ctrl),
        Protocol::Unknown => Err(format!("暂不支持的协议或地址格式: {}", source)),
    }
}
