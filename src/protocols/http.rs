//! Pure-Rust HTTP/1.1 multi-threaded Range downloader with resume & redirects,
//! plus OS-native `curl` backend for HTTPS so zero external TLS crates are needed.

use crate::protocols::DownloadOutcome;
use crate::types::{which_tool, DownloadOptions, TaskControl};
use crate::url::{percent_decode, sanitize_filename, ParsedUrl};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 8;
const MIN_SPLIT_SIZE: u64 = 128 * 1024; // 128 KB threshold for multi-connection split

#[derive(Debug)]
struct ProbeInfo {
    final_url: String,
    content_length: Option<u64>,
    accept_ranges: bool,
    suggested_name: Option<String>,
}

pub fn download(
    raw_url: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("无法创建下载目录 {}: {}", opts.out_dir.display(), e))?;

    let parsed = ParsedUrl::parse(raw_url)?;
    if parsed.scheme == "https" {
        return download_via_curl(raw_url, opts, ctrl, "HTTPS");
    }

    ctrl.set_message("正在探测服务器分片能力…");
    let probe = match probe_http(raw_url, opts) {
        Ok(p) => p,
        Err(e) => {
            if e.contains("https://") {
                return download_via_curl(&e, opts, ctrl, "HTTPS");
            }
            return Err(e);
        }
    };

    let final_parsed = ParsedUrl::parse(&probe.final_url)?;
    if final_parsed.scheme == "https" {
        return download_via_curl(&probe.final_url, opts, ctrl, "HTTPS");
    }

    let file_name = opts
        .file_name
        .as_deref()
        .map(sanitize_filename)
        .or(probe.suggested_name.clone())
        .or_else(|| final_parsed.file_name())
        .unwrap_or_else(|| "download.bin".to_string());
    let save_path = opts.out_dir.join(&file_name);
    ctrl.set_output(&file_name, &save_path.to_string_lossy());

    let conns = opts.connections.clamp(1, 32);
    if let Some(total) = probe.content_length {
        ctrl.total.store(total, Ordering::Relaxed);
        if probe.accept_ranges && total >= MIN_SPLIT_SIZE && conns > 1 {
            return download_segmented(&probe.final_url, &save_path, &file_name, total, conns, opts, ctrl);
        }
    }

    download_single(&probe.final_url, &save_path, &file_name, probe.content_length, probe.accept_ranges, opts, ctrl)
}

/// Fetches small text/binary payload into memory (used by Metalink, HLS, Tracker).
pub fn fetch_bytes(raw_url: &str, opts: &DownloadOptions) -> Result<(String, Vec<u8>), String> {
    let mut current = raw_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = ParsedUrl::parse(&current)?;
        if parsed.scheme == "https" {
            let curl = which_tool("curl")
                .ok_or_else(|| "HTTPS 需要系统自带 curl 工具（Windows 10/11 默认内置）".to_string())?;
            let mut cmd = Command::new(curl);
            cmd.arg("-fsSL")
                .arg("-A")
                .arg(&opts.user_agent)
                .arg("--max-time")
                .arg("30");
            for (k, v) in &opts.headers {
                cmd.arg("-H").arg(format!("{}: {}", k, v));
            }
            cmd.arg(&current);
            let out = cmd
                .output()
                .map_err(|e| format!("调用 curl 失败: {}", e))?;
            if !out.status.success() {
                return Err(format!("HTTPS 请求失败: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            return Ok((current, out.stdout));
        }

        let (status, headers, mut reader) = send_http_request(&parsed, "GET", None, opts)?;
        if is_redirect(status) {
            let loc = headers
                .get("location")
                .ok_or_else(|| format!("HTTP {} 缺少 Location 头", status))?;
            current = parsed.resolve(loc)?;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(format!("HTTP 请求失败，状态码: {}", status));
        }
        let body = read_http_body(&mut reader, &headers, None)?;
        return Ok((current, body));
    }
    Err("重定向次数过多".to_string())
}

fn probe_http(raw_url: &str, opts: &DownloadOptions) -> Result<ProbeInfo, String> {
    let mut current = raw_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = ParsedUrl::parse(&current)?;
        if parsed.scheme == "https" {
            return Err(current);
        }
        // Prefer HEAD; fall back to Range: bytes=0-0 GET if HEAD is disallowed.
        let (status, headers, _) = send_http_request(&parsed, "HEAD", None, opts)?;
        if is_redirect(status) {
            let loc = headers
                .get("location")
                .ok_or_else(|| format!("HTTP {} 缺少 Location 头", status))?;
            current = parsed.resolve(loc)?;
            continue;
        }
        if (200..300).contains(&status) {
            let len = headers.get("content-length").and_then(|v| v.parse::<u64>().ok());
            let accept_ranges = headers
                .get("accept-ranges")
                .map(|v| v.to_ascii_lowercase().contains("bytes"))
                .unwrap_or(false);
            let suggested_name = headers
                .get("content-disposition")
                .and_then(|v| parse_content_disposition(v));
            return Ok(ProbeInfo {
                final_url: current,
                content_length: len,
                accept_ranges,
                suggested_name,
            });
        }
        if status == 405 || status == 501 {
            let (st2, h2, _) = send_http_request(&parsed, "GET", Some((0, Some(0))), opts)?;
            if is_redirect(st2) {
                let loc = h2
                    .get("location")
                    .ok_or_else(|| format!("HTTP {} 缺少 Location 头", st2))?;
                current = parsed.resolve(loc)?;
                continue;
            }
            let total = h2
                .get("content-range")
                .and_then(|v| v.rsplit_once('/').and_then(|(_, t)| t.trim().parse::<u64>().ok()))
                .or_else(|| h2.get("content-length").and_then(|v| v.parse::<u64>().ok()));
            let accept_ranges = st2 == 206
                || h2
                    .get("accept-ranges")
                    .map(|v| v.to_ascii_lowercase().contains("bytes"))
                    .unwrap_or(false);
            let suggested_name = h2
                .get("content-disposition")
                .and_then(|v| parse_content_disposition(v));
            return Ok(ProbeInfo {
                final_url: current,
                content_length: total,
                accept_ranges,
                suggested_name,
            });
        }
        return Err(format!("HTTP 探测失败，状态码: {}", status));
    }
    Err("重定向次数过多".to_string())
}

fn download_segmented(
    url: &str,
    save_path: &Path,
    file_name: &str,
    total: u64,
    conns: usize,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    let part_path = sidecar_path(save_path, "part");
    let meta_path = sidecar_path(save_path, "meta");
    let actual_conns = conns.min(((total + MIN_SPLIT_SIZE - 1) / MIN_SPLIT_SIZE) as usize).max(1);

    // Load or initialize per-chunk resume offsets
    let mut ranges = load_or_create_ranges(&meta_path, total, actual_conns);

    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&part_path)
        .map_err(|e| format!("无法创建临时分片文件: {}", e))?;
    file.set_len(total)
        .map_err(|e| format!("无法预分配文件空间: {}", e))?;
    drop(file);

    let already_done: u64 = ranges.iter().map(|r| r.cur.saturating_sub(r.start)).sum();
    ctrl.downloaded.store(already_done, Ordering::Relaxed);
    ctrl.set_message(format!("多线程分片下载中（{} 线程）…", actual_conns));

    let shared_ranges = Arc::new(std::sync::Mutex::new(ranges.clone()));
    let mut handles = Vec::new();
    let parsed_url = ParsedUrl::parse(url)?;

    for (idx, range) in ranges.iter().cloned().enumerate() {
        if range.cur > range.end {
            continue;
        }
        let u = parsed_url.clone();
        let pp = part_path.clone();
        let mp = meta_path.clone();
        let opts_c = opts.clone();
        let ctrl_c = Arc::clone(ctrl);
        let sr = Arc::clone(&shared_ranges);

        handles.push(thread::spawn(move || -> Result<(), String> {
            let mut cur = range.cur;
            let mut attempts = 0;
            while cur <= range.end {
                if ctrl_c.is_interrupted() {
                    return Err(interrupted_err(&ctrl_c));
                }
                let result = (|| -> Result<(), String> {
                    let (status, headers, mut reader) =
                        send_http_request(&u, "GET", Some((cur, Some(range.end))), &opts_c)?;
                    if status != 206 && status != 200 {
                        return Err(format!("分片 #{} 响应异常: HTTP {}", idx, status));
                    }
                    let mut f = OpenOptions::new()
                        .write(true)
                        .open(&pp)
                        .map_err(|e| format!("打开分片文件失败: {}", e))?;
                    f.seek(SeekFrom::Start(cur))
                        .map_err(|e| format!("定位分片偏移失败: {}", e))?;

                    let mut remaining = (range.end - cur + 1) as usize;
                    let mut buf = [0u8; 32 * 1024];
                    let mut since_flush = 0usize;
                    let is_chunked = headers
                        .get("transfer-encoding")
                        .map(|v| v.to_ascii_lowercase().contains("chunked"))
                        .unwrap_or(false);
                    if is_chunked {
                        let data = read_chunked(&mut reader)?;
                        let take = data.len().min(remaining);
                        f.write_all(&data[..take])
                            .map_err(|e| format!("写入分片失败: {}", e))?;
                        cur += take as u64;
                        ctrl_c.record_bytes(take as u64);
                    } else {
                        while remaining > 0 {
                            if ctrl_c.is_interrupted() {
                                save_range_progress(&sr, idx, cur, &mp);
                                return Err(interrupted_err(&ctrl_c));
                            }
                            let to_read = buf.len().min(remaining);
                            let n = reader
                                .read(&mut buf[..to_read])
                                .map_err(|e| format!("读取分片数据失败: {}", e))?;
                            if n == 0 {
                                return Err(format!("分片 #{} 连接提前断开", idx));
                            }
                            f.write_all(&buf[..n])
                                .map_err(|e| format!("写入分片失败: {}", e))?;
                            cur += n as u64;
                            remaining -= n;
                            since_flush += n;
                            ctrl_c.record_bytes(n as u64);
                            if since_flush >= 256 * 1024 {
                                save_range_progress(&sr, idx, cur, &mp);
                                since_flush = 0;
                            }
                        }
                    }
                    save_range_progress(&sr, idx, cur, &mp);
                    Ok(())
                })();

                match result {
                    Ok(()) => break,
                    Err(e) if ctrl_c.is_interrupted() => return Err(e),
                    Err(e) => {
                        attempts += 1;
                        if attempts >= 3 {
                            return Err(e);
                        }
                        thread::sleep(Duration::from_millis(300 * attempts));
                    }
                }
            }
            Ok(())
        }));
    }

    let mut first_err = None;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("下载线程异常终止".to_string());
                }
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }

    // Update final state and atomically replace target file
    ranges = shared_ranges.lock().map(|g| g.clone()).unwrap_or(ranges);
    let _ = fs::remove_file(&meta_path);
    if save_path.exists() {
        let _ = fs::remove_file(save_path);
    }
    fs::rename(&part_path, save_path)
        .map_err(|e| format!("重命名完成文件失败: {}", e))?;
    let verified_bytes: u64 = ranges.iter().map(|r| r.cur.saturating_sub(r.start)).sum();
    ctrl.downloaded.store(verified_bytes, Ordering::Relaxed);
    ctrl.total.store(total, Ordering::Relaxed);

    Ok(DownloadOutcome {
        file_name: file_name.to_string(),
        save_path: save_path.to_path_buf(),
        bytes: total,
        message: format!("HTTP 多线程分片完成（{} 线程）", actual_conns),
    })
}

fn download_single(
    url: &str,
    save_path: &Path,
    file_name: &str,
    content_length: Option<u64>,
    accept_ranges: bool,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    let part_path = sidecar_path(save_path, "part");
    let mut existing = if accept_ranges && part_path.exists() {
        fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    if let Some(total) = content_length {
        if existing >= total && total > 0 {
            if save_path.exists() {
                let _ = fs::remove_file(save_path);
            }
            fs::rename(&part_path, save_path).map_err(|e| format!("移动完成文件失败: {}", e))?;
            ctrl.downloaded.store(total, Ordering::Relaxed);
            return Ok(DownloadOutcome {
                file_name: file_name.to_string(),
                save_path: save_path.to_path_buf(),
                bytes: total,
                message: "HTTP 断点续传完成".to_string(),
            });
        }
    }

    let parsed = ParsedUrl::parse(url)?;
    let range_req = if existing > 0 && accept_ranges {
        Some((existing, None))
    } else {
        existing = 0;
        None
    };

    ctrl.downloaded.store(existing, Ordering::Relaxed);
    ctrl.set_message(if existing > 0 {
        "正在断点续传…".to_string()
    } else {
        "HTTP 单流下载中…".to_string()
    });

    let (status, headers, mut reader) = send_http_request(&parsed, "GET", range_req, opts)?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP 下载失败，状态码: {}", status));
    }

    let appending = status == 206 && existing > 0;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(!appending)
        .append(appending)
        .open(&part_path)
        .map_err(|e| format!("无法打开临时文件: {}", e))?;

    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    let mut written = if appending { existing } else { 0 };
    if is_chunked {
        let data = read_chunked(&mut reader)?;
        file.write_all(&data).map_err(|e| format!("写入失败: {}", e))?;
        written += data.len() as u64;
        ctrl.record_bytes(data.len() as u64);
    } else {
        let mut buf = [0u8; 32 * 1024];
        loop {
            if ctrl.is_interrupted() {
                return Err(interrupted_err(ctrl));
            }
            let n = reader.read(&mut buf).map_err(|e| format!("读取响应失败: {}", e))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|e| format!("写入失败: {}", e))?;
            written += n as u64;
            ctrl.record_bytes(n as u64);
        }
    }
    drop(file);

    if save_path.exists() {
        let _ = fs::remove_file(save_path);
    }
    fs::rename(&part_path, save_path).map_err(|e| format!("完成文件重命名失败: {}", e))?;
    ctrl.total.store(written, Ordering::Relaxed);

    Ok(DownloadOutcome {
        file_name: file_name.to_string(),
        save_path: save_path.to_path_buf(),
        bytes: written,
        message: "HTTP 下载完成".to_string(),
    })
}

pub fn download_via_curl(
    raw_url: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
    label: &str,
) -> Result<DownloadOutcome, String> {
    let curl = which_tool("curl")
        .ok_or_else(|| format!("{} 下载需要系统自带 curl（Windows 10/11 / Linux / macOS 默认内置）", label))?;

    let parsed = ParsedUrl::parse(raw_url)?;
    let file_name = opts
        .file_name
        .as_deref()
        .map(sanitize_filename)
        .or_else(|| parsed.file_name())
        .unwrap_or_else(|| "download.bin".to_string());
    let save_path = opts.out_dir.join(&file_name);
    ctrl.set_output(&file_name, &save_path.to_string_lossy());
    ctrl.set_message(format!("正在通过系统安全 TLS 通道下载（{}）…", label));

    let mut cmd = Command::new(curl);
    cmd.arg("-fSL")
        .arg("-C")
        .arg("-")
        .arg("-A")
        .arg(&opts.user_agent)
        .arg("-o")
        .arg(&save_path);
    if opts.max_bytes_per_sec > 0 {
        cmd.arg("--limit-rate")
            .arg(format!("{}", opts.max_bytes_per_sec));
    }
    for (k, v) in &opts.headers {
        cmd.arg("-H").arg(format!("{}: {}", k, v));
    }
    cmd.arg(raw_url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("启动 curl 失败: {}", e))?;
    loop {
        if ctrl.is_interrupted() {
            let _ = child.kill();
            return Err(interrupted_err(ctrl));
        }
        if let Ok(meta) = fs::metadata(&save_path) {
            ctrl.downloaded.store(meta.len(), Ordering::Relaxed);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let mut stderr = String::new();
                    if let Some(mut s) = child.stderr.take() {
                        let _ = s.read_to_string(&mut stderr);
                    }
                    return Err(format!("{} 下载失败: {}", label, stderr.trim()));
                }
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(format!("等待 curl 退出失败: {}", e)),
        }
    }

    let bytes = fs::metadata(&save_path).map(|m| m.len()).unwrap_or(0);
    ctrl.downloaded.store(bytes, Ordering::Relaxed);
    ctrl.total.store(bytes, Ordering::Relaxed);

    Ok(DownloadOutcome {
        file_name,
        save_path,
        bytes,
        message: format!("{} 下载完成（支持断点续传）", label),
    })
}

fn send_http_request(
    url: &ParsedUrl,
    method: &str,
    range: Option<(u64, Option<u64>)>,
    opts: &DownloadOptions,
) -> Result<(u16, HashMap<String, String>, BufReader<TcpStream>), String> {
    let addr = format!("{}:{}", url.host, url.port);
    let sock_addr = addr
        .to_socket_addrs()
        .map_err(|e| format!("解析主机失败 ({}): {}", addr, e))?
        .next()
        .ok_or_else(|| format!("未找到主机地址: {}", addr))?;

    let mut stream = TcpStream::connect_timeout(&sock_addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("连接 {} 失败: {}", addr, e))?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: close\r\n",
        method,
        url.request_target(),
        url.host_header(),
        opts.user_agent
    );
    if let Some((start, end)) = range {
        match end {
            Some(e) => req.push_str(&format!("Range: bytes={}-{}\r\n", start, e)),
            None => req.push_str(&format!("Range: bytes={}-\r\n", start)),
        }
    }
    for (k, v) in &opts.headers {
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送 HTTP 请求失败: {}", e))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("读取响应状态行失败: {}", e))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("无效的 HTTP 状态行: {}", status_line.trim()))?;

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("读取响应头失败: {}", e))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((status, headers, reader))
}

fn read_http_body(
    reader: &mut BufReader<TcpStream>,
    headers: &HashMap<String, String>,
    limit: Option<usize>,
) -> Result<Vec<u8>, String> {
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if is_chunked {
        return read_chunked(reader);
    }
    let mut body = Vec::new();
    if let Some(lim) = limit {
        let mut limited = reader.take(lim as u64);
        limited
            .read_to_end(&mut body)
            .map_err(|e| format!("读取响应体失败: {}", e))?;
    } else {
        reader
            .read_to_end(&mut body)
            .map_err(|e| format!("读取响应体失败: {}", e))?;
    }
    Ok(body)
}

fn read_chunked(reader: &mut BufReader<TcpStream>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .map_err(|e| format!("读取分块长度失败: {}", e))?;
        if n == 0 {
            break;
        }
        let hex = size_line.split(';').next().unwrap_or("").trim();
        if hex.is_empty() {
            continue;
        }
        let size = usize::from_str_radix(hex, 16)
            .map_err(|_| format!("无效分块长度: {}", hex))?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        reader
            .read_exact(&mut chunk)
            .map_err(|e| format!("读取分块数据失败: {}", e))?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok(out)
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn parse_content_disposition(header: &str) -> Option<String> {
    for part in header.split(';') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("filename*=") {
            let clean = v.trim_matches('"');
            if let Some((_, encoded)) = clean.rsplit_once("''") {
                return Some(sanitize_filename(&percent_decode(encoded)));
            }
            return Some(sanitize_filename(&percent_decode(clean)));
        }
        if let Some(v) = p.strip_prefix("filename=") {
            let clean = v.trim_matches('"');
            if !clean.is_empty() {
                return Some(sanitize_filename(clean));
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct ChunkRange {
    start: u64,
    cur: u64,
    end: u64,
}

fn sidecar_path(path: &Path, ext: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".omni.{}", ext));
    path.with_file_name(name)
}

fn load_or_create_ranges(meta_path: &Path, total: u64, conns: usize) -> Vec<ChunkRange> {
    if let Ok(text) = fs::read_to_string(meta_path) {
        let mut lines = text.lines();
        if let Some(hdr) = lines.next() {
            if hdr.trim().parse::<u64>().ok() == Some(total) {
                let mut loaded = Vec::new();
                for line in lines {
                    let parts: Vec<&str> = line.split(':').collect();
                    if parts.len() == 3 {
                        if let (Ok(s), Ok(c), Ok(e)) = (
                            parts[0].parse::<u64>(),
                            parts[1].parse::<u64>(),
                            parts[2].parse::<u64>(),
                        ) {
                            loaded.push(ChunkRange { start: s, cur: c, end: e });
                        }
                    }
                }
                if !loaded.is_empty() {
                    return loaded;
                }
            }
        }
    }

    let chunk_size = total / conns as u64;
    let mut ranges = Vec::with_capacity(conns);
    for i in 0..conns {
        let start = i as u64 * chunk_size;
        let end = if i + 1 == conns {
            total - 1
        } else {
            (i as u64 + 1) * chunk_size - 1
        };
        ranges.push(ChunkRange {
            start,
            cur: start,
            end,
        });
    }
    ranges
}

fn save_range_progress(
    shared: &Arc<std::sync::Mutex<Vec<ChunkRange>>>,
    idx: usize,
    cur: u64,
    meta_path: &Path,
) {
    if let Ok(mut guard) = shared.lock() {
        if let Some(r) = guard.get_mut(idx) {
            r.cur = cur;
        }
        let total = guard.last().map(|r| r.end + 1).unwrap_or(0);
        let mut text = format!("{}\n", total);
        for r in guard.iter() {
            text.push_str(&format!("{}:{}:{}\n", r.start, r.cur, r.end));
        }
        let _ = fs::write(meta_path, text);
    }
}

fn interrupted_err(ctrl: &TaskControl) -> String {
    if ctrl.canceled.load(Ordering::Relaxed) {
        "任务已取消".to_string()
    } else {
        "任务已暂停".to_string()
    }
}
