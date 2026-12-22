//! Pure-Rust BitTorrent core: Bencode codec, .torrent metadata & info_hash (SHA-1),
//! Magnet URI parser (hex & Base32), HTTP Tracker announce + compact peer list decoder.
//! Delegates full DHT/uTP swarm downloading to `aria2c` when present on PATH.

use crate::hash::{from_base32, from_hex, sha1_bytes, to_hex};
use crate::protocols::{http, DownloadOutcome};
use crate::types::{which_tool, DownloadOptions, TaskControl};
use crate::url::{percent_decode, percent_encode_bytes, sanitize_filename};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum Bencode {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Bencode>),
    Dict(BTreeMap<Vec<u8>, Bencode>),
}

impl Bencode {
    pub fn decode(data: &[u8]) -> Result<(Bencode, usize), String> {
        let first = *data.first().ok_or_else(|| "Bencode 数据为空".to_string())?;
        match first {
            b'i' => {
                let end = data
                    .iter()
                    .position(|&b| b == b'e')
                    .ok_or_else(|| "Bencode 整数缺少 'e'".to_string())?;
                let s = std::str::from_utf8(&data[1..end])
                    .map_err(|_| "Bencode 整数非 UTF-8".to_string())?;
                let v = s
                    .parse::<i64>()
                    .map_err(|_| format!("Bencode 整数无效: {}", s))?;
                Ok((Bencode::Int(v), end + 1))
            }
            b'l' => {
                let mut pos = 1;
                let mut list = Vec::new();
                while pos < data.len() && data[pos] != b'e' {
                    let (item, consumed) = Bencode::decode(&data[pos..])?;
                    list.push(item);
                    pos += consumed;
                }
                if pos >= data.len() {
                    return Err("Bencode 列表未闭合".to_string());
                }
                Ok((Bencode::List(list), pos + 1))
            }
            b'd' => {
                let mut pos = 1;
                let mut map = BTreeMap::new();
                while pos < data.len() && data[pos] != b'e' {
                    let (k, kc) = Bencode::decode(&data[pos..])?;
                    pos += kc;
                    let key_bytes = match k {
                        Bencode::Bytes(b) => b,
                        _ => return Err("Bencode 字典键必须是字节串".to_string()),
                    };
                    let (v, vc) = Bencode::decode(&data[pos..])?;
                    pos += vc;
                    map.insert(key_bytes, v);
                }
                if pos >= data.len() {
                    return Err("Bencode 字典未闭合".to_string());
                }
                Ok((Bencode::Dict(map), pos + 1))
            }
            b'0'..=b'9' => {
                let colon = data
                    .iter()
                    .position(|&b| b == b':')
                    .ok_or_else(|| "Bencode 字节串缺少 ':'".to_string())?;
                let len_str = std::str::from_utf8(&data[..colon])
                    .map_err(|_| "Bencode 长度非 UTF-8".to_string())?;
                let len = len_str
                    .parse::<usize>()
                    .map_err(|_| format!("Bencode 长度无效: {}", len_str))?;
                let start = colon + 1;
                let end = start + len;
                if end > data.len() {
                    return Err("Bencode 字节串越界".to_string());
                }
                Ok((Bencode::Bytes(data[start..end].to_vec()), end))
            }
            other => Err(format!("Bencode 非法前缀字节: 0x{:02x}", other)),
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Bencode::Int(v) => {
                out.push(b'i');
                out.extend_from_slice(v.to_string().as_bytes());
                out.push(b'e');
            }
            Bencode::Bytes(b) => {
                out.extend_from_slice(b.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(b);
            }
            Bencode::List(items) => {
                out.push(b'l');
                for item in items {
                    item.encode(out);
                }
                out.push(b'e');
            }
            Bencode::Dict(map) => {
                out.push(b'd');
                for (k, v) in map {
                    out.extend_from_slice(k.len().to_string().as_bytes());
                    out.push(b':');
                    out.extend_from_slice(k);
                    v.encode(out);
                }
                out.push(b'e');
            }
        }
    }

    pub fn get_dict(&self, key: &str) -> Option<&Bencode> {
        match self {
            Bencode::Dict(m) => m.get(key.as_bytes()),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<String> {
        match self {
            Bencode::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Bencode::Int(v) => Some(*v),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub name: String,
    pub info_hash: [u8; 20],
    pub info_hash_hex: String,
    pub piece_length: u64,
    pub total_length: u64,
    pub trackers: Vec<String>,
    pub files: Vec<(String, u64)>,
}

#[derive(Debug, Clone)]
pub struct MagnetMeta {
    pub info_hash: [u8; 20],
    pub info_hash_hex: String,
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
}

pub fn parse_torrent_bytes(data: &[u8]) -> Result<TorrentMeta, String> {
    let (root, _) = Bencode::decode(data)?;
    let info = root
        .get_dict("info")
        .ok_or_else(|| ".torrent 文件缺少 info 字典".to_string())?;

    let mut info_encoded = Vec::new();
    info.encode(&mut info_encoded);
    let info_hash = sha1_bytes(&info_encoded);
    let info_hash_hex = to_hex(&info_hash);

    let name = info
        .get_dict("name")
        .and_then(|v| v.as_str())
        .map(|s| sanitize_filename(&s))
        .unwrap_or_else(|| format!("{}.bt", &info_hash_hex[..12]));
    let piece_length = info
        .get_dict("piece length")
        .and_then(|v| v.as_int())
        .unwrap_or(0)
        .max(0) as u64;

    let mut files = Vec::new();
    let total_length = if let Some(len) = info.get_dict("length").and_then(|v| v.as_int()) {
        let l = len.max(0) as u64;
        files.push((name.clone(), l));
        l
    } else if let Some(Bencode::List(list)) = info.get_dict("files") {
        let mut sum = 0u64;
        for f in list {
            let l = f.get_dict("length").and_then(|v| v.as_int()).unwrap_or(0).max(0) as u64;
            let p = if let Some(Bencode::List(parts)) = f.get_dict("path") {
                parts
                    .iter()
                    .filter_map(|part| part.as_str())
                    .collect::<Vec<_>>()
                    .join("/")
            } else {
                "file.bin".to_string()
            };
            sum += l;
            files.push((p, l));
        }
        sum
    } else {
        0
    };

    let mut trackers = Vec::new();
    if let Some(a) = root.get_dict("announce").and_then(|v| v.as_str()) {
        trackers.push(a);
    }
    if let Some(Bencode::List(tiers)) = root.get_dict("announce-list") {
        for tier in tiers {
            if let Bencode::List(urls) = tier {
                for u in urls {
                    if let Some(us) = u.as_str() {
                        if !trackers.contains(&us) {
                            trackers.push(us);
                        }
                    }
                }
            }
        }
    }

    Ok(TorrentMeta {
        name,
        info_hash,
        info_hash_hex,
        piece_length,
        total_length,
        trackers,
        files,
    })
}

pub fn parse_magnet(uri: &str) -> Result<MagnetMeta, String> {
    let query = uri
        .trim()
        .strip_prefix("magnet:?")
        .ok_or_else(|| "无效的 Magnet 磁力链接".to_string())?;

    let mut info_hash_bytes: Option<Vec<u8>> = None;
    let mut display_name = None;
    let mut trackers = Vec::new();

    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let key = k.to_ascii_lowercase();
        let val = percent_decode(v);
        match key.as_str() {
            "xt" => {
                if let Some(h) = val.strip_prefix("urn:btih:") {
                    if h.len() == 40 {
                        info_hash_bytes = from_hex(h);
                    } else if h.len() == 32 {
                        info_hash_bytes = from_base32(h);
                    }
                }
            }
            "dn" => display_name = Some(sanitize_filename(&val)),
            "tr" => trackers.push(val),
            _ => {}
        }
    }

    let raw = info_hash_bytes.ok_or_else(|| "Magnet 链接缺少有效的 urn:btih 哈希".to_string())?;
    if raw.len() != 20 {
        return Err("Magnet btih 哈希长度必须为 20 字节".to_string());
    }
    let mut info_hash = [0u8; 20];
    info_hash.copy_from_slice(&raw);
    let info_hash_hex = to_hex(&info_hash);

    Ok(MagnetMeta {
        info_hash,
        info_hash_hex,
        display_name,
        trackers,
    })
}

/// Announces to an HTTP tracker and decodes compact IPv4 peers (6 bytes each).
pub fn announce_http_tracker(
    tracker_url: &str,
    info_hash: &[u8; 20],
    left: u64,
    opts: &DownloadOptions,
) -> Result<Vec<String>, String> {
    let sep = if tracker_url.contains('?') { "&" } else { "?" };
    let peer_id = b"-OM0100-123456789012";
    let url = format!(
        "{}{}info_hash={}&peer_id={}&port=6881&uploaded=0&downloaded=0&left={}&compact=1",
        tracker_url,
        sep,
        percent_encode_bytes(info_hash),
        percent_encode_bytes(peer_id),
        left
    );
    let (_, body) = http::fetch_bytes(&url, opts)?;
    let (resp, _) = Bencode::decode(&body)?;
    if let Some(reason) = resp.get_dict("failure reason").and_then(|v| v.as_str()) {
        return Err(format!("Tracker 拒绝请求: {}", reason));
    }
    let mut peers = Vec::new();
    if let Some(Bencode::Bytes(compact)) = resp.get_dict("peers") {
        for chunk in compact.chunks_exact(6) {
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            peers.push(format!("{}.{}.{}.{}:{}", chunk[0], chunk[1], chunk[2], chunk[3], port));
        }
    }
    Ok(peers)
}

pub fn download_torrent(
    source: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("无法创建下载目录: {}", e))?;

    let bytes = if source.contains("://") {
        ctrl.set_message("正在下载 .torrent 种子元数据…");
        let (_, b) = http::fetch_bytes(source, opts)?;
        b
    } else {
        fs::read(Path::new(source))
            .map_err(|e| format!("读取种子文件失败: {}", e))?
    };

    let meta = parse_torrent_bytes(&bytes)?;
    ctrl.set_output(&meta.name, &opts.out_dir.join(&meta.name).to_string_lossy());
    ctrl.total.store(meta.total_length, Ordering::Relaxed);

    if let Some(aria2) = which_tool("aria2c") {
        let local_torrent = opts.out_dir.join(format!("{}.torrent", meta.info_hash_hex));
        if !Path::new(source).exists() {
            fs::write(&local_torrent, &bytes)
                .map_err(|e| format!("保存临时种子失败: {}", e))?;
        }
        let target = if Path::new(source).exists() {
            source.to_string()
        } else {
            local_torrent.to_string_lossy().into_owned()
        };
        return run_aria2c(&aria2, &target, &meta.name, opts, ctrl);
    }

    // Pure-Rust fallback: persist parsed metadata & probe HTTP trackers for peers.
    let mut peer_count = 0usize;
    for tr in meta.trackers.iter().take(3) {
        if tr.starts_with("http://") || tr.starts_with("https://") {
            if let Ok(peers) = announce_http_tracker(tr, &meta.info_hash, meta.total_length, opts) {
                peer_count += peers.len();
            }
        }
    }
    Err(format!(
        "已成功解析种子「{}」（info_hash: {}，文件数: {}，大小: {} B，发现 HTTP Tracker 节点: {} 个）。完整 DHT/P2P 群集下载请将 aria2c 放入同目录或 PATH。",
        meta.name,
        meta.info_hash_hex,
        meta.files.len(),
        meta.total_length,
        peer_count
    ))
}

pub fn download_magnet(
    uri: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("无法创建下载目录: {}", e))?;

    let meta = parse_magnet(uri)?;
    let display = meta
        .display_name
        .clone()
        .unwrap_or_else(|| meta.info_hash_hex.clone());
    ctrl.set_output(&display, &opts.out_dir.join(&display).to_string_lossy());

    if let Some(aria2) = which_tool("aria2c") {
        return run_aria2c(&aria2, uri, &display, opts, ctrl);
    }

    let mut peer_count = 0usize;
    for tr in meta.trackers.iter().take(3) {
        if tr.starts_with("http://") || tr.starts_with("https://") {
            if let Ok(peers) = announce_http_tracker(tr, &meta.info_hash, 0, opts) {
                peer_count += peers.len();
            }
        }
    }
    Err(format!(
        "已成功解析磁力链接「{}」（info_hash: {}，Tracker: {} 个，发现节点: {} 个）。完整 DHT/P2P 群集下载请将 aria2c 放入同目录或 PATH。",
        display,
        meta.info_hash_hex,
        meta.trackers.len(),
        peer_count
    ))
}

fn run_aria2c(
    aria2: &Path,
    target: &str,
    display_name: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    ctrl.set_message(format!("正在通过 P2P 引擎 (aria2c) 下载「{}」…", display_name));
    let mut cmd = Command::new(aria2);
    cmd.arg("--seed-time=0")
        .arg("--dir")
        .arg(&opts.out_dir)
        .arg("--summary-interval=1")
        .arg("--file-allocation=none");
    if opts.max_bytes_per_sec > 0 {
        cmd.arg(format!("--max-overall-download-limit={}", opts.max_bytes_per_sec));
    }
    cmd.arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("启动 aria2c 失败: {}", e))?;
    loop {
        if ctrl.is_interrupted() {
            let _ = child.kill();
            return Err(if ctrl.canceled.load(Ordering::Relaxed) {
                "任务已取消".to_string()
            } else {
                "任务已暂停".to_string()
            });
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err("aria2c P2P 下载未成功退出，请检查 Tracker / DHT 连通性".to_string());
                }
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(250)),
            Err(e) => return Err(format!("等待 aria2c 失败: {}", e)),
        }
    }

    let save_path = opts.out_dir.join(display_name);
    let bytes = fs::metadata(&save_path).map(|m| m.len()).unwrap_or(0);
    ctrl.downloaded.store(bytes, Ordering::Relaxed);
    ctrl.total.store(bytes, Ordering::Relaxed);

    Ok(DownloadOutcome {
        file_name: display_name.to_string(),
        save_path,
        bytes,
        message: "BitTorrent / 磁力下载完成".to_string(),
    })
}
