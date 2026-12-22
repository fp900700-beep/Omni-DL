//! Pure-Rust HLS / M3U8 playlist parser (Master + Media playlists),
//! concurrent segment downloader, binary merger, and optional `ffmpeg -c copy` MP4 remux.

use crate::protocols::{http, DownloadOutcome};
use crate::types::{which_tool, DownloadOptions, TaskControl};
use crate::url::{sanitize_filename, ParsedUrl};
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum Playlist {
    Master(Vec<(u64, String)>),
    Media {
        init_map: Option<String>,
        segments: Vec<String>,
        encrypted: bool,
    },
}

pub fn parse_playlist(text: &str, base_url: &str) -> Result<Playlist, String> {
    let base = ParsedUrl::parse(base_url)?;
    let lines: Vec<&str> = text.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    if !lines.iter().any(|l| l.starts_with("#EXTM3U")) {
        return Err("不是有效的 M3U8 播放列表（缺少 #EXTM3U 头）".to_string());
    }

    // Check if Master playlist
    let mut variants = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some(rest) = lines[i].strip_prefix("#EXT-X-STREAM-INF:") {
            let bw = extract_bandwidth(rest).unwrap_or(0);
            if i + 1 < lines.len() && !lines[i + 1].starts_with('#') {
                variants.push((bw, base.resolve(lines[i + 1])?));
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    if !variants.is_empty() {
        variants.sort_by(|a, b| b.0.cmp(&a.0));
        return Ok(Playlist::Master(variants));
    }

    // Media playlist
    let mut init_map = None;
    let mut segments = Vec::new();
    let mut encrypted = false;
    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = extract_quoted(rest, "URI") {
                init_map = Some(base.resolve(&uri)?);
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            if !rest.contains("METHOD=NONE") {
                encrypted = true;
            }
        } else if !line.starts_with('#') {
            segments.push(base.resolve(line)?);
        }
    }

    if segments.is_empty() {
        return Err("M3U8 播放列表中未找到分片地址".to_string());
    }
    Ok(Playlist::Media {
        init_map,
        segments,
        encrypted,
    })
}

pub fn download(
    raw_url: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("无法创建下载目录: {}", e))?;

    ctrl.set_message("正在解析 M3U8 播放列表…");
    let (resolved_url, body) = http::fetch_bytes(raw_url, opts)?;
    let text = String::from_utf8(body).map_err(|_| "M3U8 播放列表编码无效".to_string())?;
    let mut current_url = resolved_url;
    let playlist = match parse_playlist(&text, &current_url)? {
        Playlist::Master(variants) => {
            let best = &variants[0].1;
            ctrl.set_message(format!("已选择最高码率子列表（{} bps）…", variants[0].0));
            let (u2, b2) = http::fetch_bytes(best, opts)?;
            current_url = u2;
            let t2 = String::from_utf8(b2).map_err(|_| "子 M3U8 编码无效".to_string())?;
            parse_playlist(&t2, &current_url)?
        }
        other => other,
    };

    let (init_map, segments, encrypted) = match playlist {
        Playlist::Media {
            init_map,
            segments,
            encrypted,
        } => (init_map, segments, encrypted),
        _ => return Err("嵌套超过两层的 Master M3U8 暂不支持".to_string()),
    };

    if encrypted {
        return Err("检测到加密 HLS 流（EXT-X-KEY 非 NONE）；本工具不绕过加密/DRM 保护".to_string());
    }

    let parsed = ParsedUrl::parse(&current_url)?;
    let base_stem = opts
        .file_name
        .as_deref()
        .map(sanitize_filename)
        .or_else(|| parsed.file_name())
        .map(|n| n.trim_end_matches(".m3u8").trim_end_matches(".M3U8").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "hls_video".to_string());

    let ext = if init_map.is_some() { "mp4" } else { "ts" };
    let file_name = if base_stem.contains('.') {
        base_stem
    } else {
        format!("{}.{}", base_stem, ext)
    };
    let merged_path = opts.out_dir.join(&file_name);
    ctrl.set_output(&file_name, &merged_path.to_string_lossy());

    let init_bytes = match init_map {
        Some(ref u) => Some(http::fetch_bytes(u, opts)?.1),
        None => None,
    };

    let total_segs = segments.len();
    ctrl.total.store(total_segs as u64, Ordering::Relaxed);
    ctrl.downloaded.store(0, Ordering::Relaxed);
    ctrl.set_message(format!("正在并发下载 {} 个 HLS 分片…", total_segs));

    let seg_results: Arc<Mutex<Vec<Option<Vec<u8>>>>> =
        Arc::new(Mutex::new(vec![None; total_segs]));
    let next_idx = Arc::new(AtomicUsize::new(0));
    let done_count = Arc::new(AtomicUsize::new(0));
    let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let workers = opts.connections.clamp(1, 16).min(total_segs);

    let mut handles = Vec::new();
    for _ in 0..workers {
        let segs = segments.clone();
        let res_vec = Arc::clone(&seg_results);
        let idx_counter = Arc::clone(&next_idx);
        let done = Arc::clone(&done_count);
        let ferr = Arc::clone(&first_err);
        let opts_c = opts.clone();
        let ctrl_c = Arc::clone(ctrl);

        handles.push(thread::spawn(move || {
            loop {
                if ctrl_c.is_interrupted() || ferr.lock().map(|g| g.is_some()).unwrap_or(true) {
                    break;
                }
                let idx = idx_counter.fetch_add(1, Ordering::Relaxed);
                if idx >= segs.len() {
                    break;
                }
                let mut ok_data = None;
                let mut last_e = String::new();
                for attempt in 0..3 {
                    if ctrl_c.is_interrupted() {
                        break;
                    }
                    match http::fetch_bytes(&segs[idx], &opts_c) {
                        Ok((_, data)) => {
                            ok_data = Some(data);
                            break;
                        }
                        Err(e) => {
                            last_e = e;
                            thread::sleep(Duration::from_millis(200 * (attempt + 1)));
                        }
                    }
                }
                match ok_data {
                    Some(data) => {
                        if let Ok(mut g) = res_vec.lock() {
                            g[idx] = Some(data);
                        }
                        let c = done.fetch_add(1, Ordering::Relaxed) + 1;
                        ctrl_c.downloaded.store(c as u64, Ordering::Relaxed);
                        ctrl_c.set_message(format!("HLS 分片进度: {}/{}", c, segs.len()));
                    }
                    None => {
                        if let Ok(mut g) = ferr.lock() {
                            if g.is_none() {
                                *g = Some(format!("分片 #{} 下载失败: {}", idx, last_e));
                            }
                        }
                        break;
                    }
                }
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }
    if ctrl.is_interrupted() {
        return Err(if ctrl.canceled.load(Ordering::Relaxed) {
            "任务已取消".to_string()
        } else {
            "任务已暂停".to_string()
        });
    }
    if let Some(err) = first_err.lock().ok().and_then(|g| g.clone()) {
        return Err(err);
    }

    ctrl.set_message("正在合并 HLS 分片…");
    let mut out_file = File::create(&merged_path)
        .map_err(|e| format!("创建合并视频文件失败: {}", e))?;
    let mut total_bytes = 0u64;
    if let Some(init) = init_bytes {
        out_file.write_all(&init).map_err(|e| format!("写入 init 分片失败: {}", e))?;
        total_bytes += init.len() as u64;
    }
    let guard = seg_results
        .lock()
        .map_err(|_| "获取 HLS 分片结果失败".to_string())?;
    for (idx, item) in guard.iter().enumerate() {
        let data = item
            .as_ref()
            .ok_or_else(|| format!("缺失 HLS 分片 #{}", idx))?;
        out_file
            .write_all(data)
            .map_err(|e| format!("合并分片 #{} 失败: {}", idx, e))?;
        total_bytes += data.len() as u64;
    }
    drop(guard);
    drop(out_file);

    // Optional lossless MP4 remux when ffmpeg is available and merged output is .ts
    let (final_name, final_path): (String, PathBuf) =
        if opts.remux_mp4 && ext == "ts" {
            if let Some(ffmpeg) = which_tool("ffmpeg") {
                let mp4_path = merged_path.with_extension("mp4");
                ctrl.set_message("正在调用 ffmpeg 无损封装为 MP4…");
                let ok = Command::new(ffmpeg)
                    .args(["-y", "-i"])
                    .arg(&merged_path)
                    .args(["-c", "copy"])
                    .arg(&mp4_path)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok && mp4_path.exists() {
                    let _ = fs::remove_file(&merged_path);
                    let name = mp4_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    total_bytes = fs::metadata(&mp4_path).map(|m| m.len()).unwrap_or(total_bytes);
                    (name, mp4_path)
                } else {
                    (file_name, merged_path)
                }
            } else {
                (file_name, merged_path)
            }
        } else {
            (file_name, merged_path)
        };

    ctrl.downloaded.store(total_bytes, Ordering::Relaxed);
    ctrl.total.store(total_bytes, Ordering::Relaxed);
    ctrl.set_output(&final_name, &final_path.to_string_lossy());

    Ok(DownloadOutcome {
        file_name: final_name,
        save_path: final_path,
        bytes: total_bytes,
        message: format!("HLS 合并完成（共 {} 个分片）", total_segs),
    })
}

fn extract_bandwidth(attrs: &str) -> Option<u64> {
    for part in attrs.split(',') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("BANDWIDTH=") {
            return v.trim().parse::<u64>().ok();
        }
    }
    None
}

fn extract_quoted(attrs: &str, key: &str) -> Option<String> {
    let needle = format!("{}=\"", key);
    let idx = attrs.find(&needle)?;
    let rest = &attrs[idx + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}
