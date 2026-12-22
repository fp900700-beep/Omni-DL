//! Pure-Rust local HTTP/1.1 Web UI & REST API server (binds strictly to 127.0.0.1).

use crate::json::Json;
use crate::manager::DownloadManager;
use crate::protocols::{metalink, torrent};
use crate::types::{which_tool, Protocol};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

const INDEX_HTML: &str = include_str!("index.html");
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024; // 2 MB API body guard

pub fn serve(manager: DownloadManager, port: u16, open_browser: bool) -> Result<(), String> {
    let bind_addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&bind_addr)
        .map_err(|e| format!("无法绑定本地端口 {}: {}", bind_addr, e))?;
    let url = format!("http://{}", bind_addr);
    println!("omni-dl 桌面管理界面已启动: {}", url);
    println!("默认下载目录: {}", manager.out_dir().display());
    println!("按 Ctrl+C 退出。");

    if open_browser {
        try_open_browser(&url);
    }

    for stream in listener.incoming() {
        match stream {
            Ok(sock) => {
                let mgr = manager.clone();
                thread::spawn(move || {
                    let _ = handle_client(sock, mgr);
                });
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn handle_client(stream: TcpStream, manager: DownloadManager) -> Result<(), String> {
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return send_json(&mut writer, 400, &err_json("无效请求"));
    }
    let method = parts[0];
    let path = parts[1].split('?').next().unwrap_or("/");

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap_or(0);
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    if content_length > MAX_BODY_BYTES {
        return send_json(&mut writer, 413, &err_json("请求体过大"));
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    }
    let body_str = String::from_utf8_lossy(&body);

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => send_html(&mut writer, INDEX_HTML),
        ("GET", "/api/status") => send_json(&mut writer, 200, &build_status_json(&manager)),
        ("GET", "/api/tasks") => {
            let items = manager.list().into_iter().map(|t| t.to_json()).collect();
            let mut m = BTreeMap::new();
            m.insert("tasks".into(), Json::Array(items));
            send_json(&mut writer, 200, &Json::Object(m))
        }
        ("POST", "/api/tasks") => {
            let parsed = match Json::parse(&body_str) {
                Ok(j) => j,
                Err(e) => return send_json(&mut writer, 400, &err_json(&format!("JSON 解析失败: {}", e))),
            };
            let file_name = parsed.get("file_name").and_then(|v| v.as_str()).map(|s| s.to_string());
            let conns = parsed.get("connections").and_then(|v| v.as_u64()).map(|n| n as usize);
            let rate = parsed.get("max_rate_bps").and_then(|v| v.as_u64());

            let mut created = Vec::new();
            let mut errors = Vec::new();

            if let Some(arr) = parsed.get("urls").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(u) = item.as_str() {
                        match manager.add_task(u.to_string(), None, conns, rate) {
                            Ok(t) => created.push(t.to_json()),
                            Err(e) => errors.push(Json::String(e)),
                        }
                    }
                }
            } else if let Some(u) = parsed.get("url").and_then(|v| v.as_str()) {
                match manager.add_task(u.to_string(), file_name, conns, rate) {
                    Ok(t) => created.push(t.to_json()),
                    Err(e) => return send_json(&mut writer, 400, &err_json(&e)),
                }
            } else {
                return send_json(&mut writer, 400, &err_json("缺少 url 或 urls 字段"));
            }

            let mut m = BTreeMap::new();
            m.insert("ok".into(), Json::Bool(true));
            m.insert("created".into(), Json::Array(created));
            m.insert("errors".into(), Json::Array(errors));
            send_json(&mut writer, 200, &Json::Object(m))
        }
        ("POST", "/api/settings") => {
            let parsed = match Json::parse(&body_str) {
                Ok(j) => j,
                Err(e) => return send_json(&mut writer, 400, &err_json(&format!("JSON 解析失败: {}", e))),
            };
            let out_dir = parsed
                .get("out_dir")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            let max_rate = parsed.get("max_rate_bps").and_then(|v| v.as_u64());
            let conns = parsed.get("connections").and_then(|v| v.as_u64()).map(|n| n as usize);
            manager.update_settings(out_dir, max_rate, conns);
            send_json(&mut writer, 200, &build_status_json(&manager))
        }
        ("POST", "/api/inspect") => {
            let parsed = match Json::parse(&body_str) {
                Ok(j) => j,
                Err(e) => return send_json(&mut writer, 400, &err_json(&e)),
            };
            let Some(target) = parsed.get("source").and_then(|v| v.as_str()) else {
                return send_json(&mut writer, 400, &err_json("缺少 source 字段"));
            };
            match inspect_source(target) {
                Ok(info) => send_json(&mut writer, 200, &info),
                Err(e) => send_json(&mut writer, 400, &err_json(&e)),
            }
        }
        ("POST", p) if p.starts_with("/api/tasks/") => {
            let rest = &p["/api/tasks/".len()..];
            let Some((id_str, action)) = rest.split_once('/') else {
                return send_json(&mut writer, 404, &err_json("未知接口"));
            };
            let Ok(id) = id_str.parse::<u64>() else {
                return send_json(&mut writer, 400, &err_json("无效任务 ID"));
            };
            let res = match action {
                "pause" => manager.pause(id),
                "resume" => manager.resume(id),
                "cancel" => manager.cancel(id),
                "delete" => manager.remove(id),
                _ => return send_json(&mut writer, 404, &err_json("未知操作")),
            };
            match res {
                Ok(()) => send_json(&mut writer, 200, &ok_json()),
                Err(e) => send_json(&mut writer, 400, &err_json(&e)),
            }
        }
        _ => send_json(&mut writer, 404, &err_json("资源不存在")),
    }
}

pub fn inspect_source(source: &str) -> Result<Json, String> {
    let proto = Protocol::detect(source);
    let mut m = BTreeMap::new();
    m.insert("protocol".into(), Json::String(proto.as_str().into()));
    match proto {
        Protocol::Magnet => {
            let meta = torrent::parse_magnet(source)?;
            m.insert("info_hash".into(), Json::String(meta.info_hash_hex));
            m.insert(
                "name".into(),
                meta.display_name.map(Json::String).unwrap_or(Json::Null),
            );
            m.insert(
                "trackers".into(),
                Json::Array(meta.trackers.into_iter().map(Json::String).collect()),
            );
        }
        Protocol::Torrent => {
            let data = fs::read(Path::new(source))
                .map_err(|e| format!("读取种子文件失败: {}", e))?;
            let meta = torrent::parse_torrent_bytes(&data)?;
            m.insert("name".into(), Json::String(meta.name));
            m.insert("info_hash".into(), Json::String(meta.info_hash_hex));
            m.insert("total_length".into(), Json::Number(meta.total_length as f64));
            m.insert("piece_length".into(), Json::Number(meta.piece_length as f64));
            m.insert(
                "trackers".into(),
                Json::Array(meta.trackers.into_iter().map(Json::String).collect()),
            );
            m.insert(
                "files".into(),
                Json::Array(
                    meta.files
                        .into_iter()
                        .map(|(p, sz)| {
                            let mut fm = BTreeMap::new();
                            fm.insert("path".into(), Json::String(p));
                            fm.insert("size".into(), Json::Number(sz as f64));
                            Json::Object(fm)
                        })
                        .collect(),
                ),
            );
        }
        Protocol::Metalink => {
            let text = fs::read_to_string(Path::new(source))
                .map_err(|e| format!("读取 Metalink 失败: {}", e))?;
            let entries = metalink::parse_xml(&text)?;
            let first = &entries[0];
            m.insert("name".into(), Json::String(first.name.clone()));
            m.insert(
                "total_length".into(),
                first.size.map(|s| Json::Number(s as f64)).unwrap_or(Json::Null),
            );
            m.insert(
                "sha256".into(),
                first.sha256.clone().map(Json::String).unwrap_or(Json::Null),
            );
            m.insert(
                "mirrors".into(),
                Json::Array(first.mirrors.iter().cloned().map(Json::String).collect()),
            );
        }
        _ => {
            m.insert("source".into(), Json::String(source.to_string()));
        }
    }
    Ok(Json::Object(m))
}

fn build_status_json(manager: &DownloadManager) -> Json {
    let mut caps = BTreeMap::new();
    caps.insert("http_native".into(), Json::Bool(true));
    caps.insert("ftp_native".into(), Json::Bool(true));
    caps.insert("metalink_native".into(), Json::Bool(true));
    caps.insert("hls_native".into(), Json::Bool(true));
    caps.insert("torrent_parse_native".into(), Json::Bool(true));
    caps.insert("curl".into(), Json::Bool(which_tool("curl").is_some()));
    caps.insert("sftp".into(), Json::Bool(which_tool("sftp").is_some()));
    caps.insert("aria2c".into(), Json::Bool(which_tool("aria2c").is_some()));
    caps.insert("ffmpeg".into(), Json::Bool(which_tool("ffmpeg").is_some()));

    let mut m = BTreeMap::new();
    m.insert("version".into(), Json::String(env!("CARGO_PKG_VERSION").into()));
    m.insert(
        "out_dir".into(),
        Json::String(manager.out_dir().to_string_lossy().into_owned()),
    );
    m.insert("max_rate_bps".into(), Json::Number(manager.global_rate_bps() as f64));
    m.insert("connections".into(), Json::Number(manager.default_connections() as f64));
    m.insert("capabilities".into(), Json::Object(caps));
    Json::Object(m)
}

fn ok_json() -> Json {
    let mut m = BTreeMap::new();
    m.insert("ok".into(), Json::Bool(true));
    Json::Object(m)
}

fn err_json(msg: &str) -> Json {
    let mut m = BTreeMap::new();
    m.insert("ok".into(), Json::Bool(false));
    m.insert("error".into(), Json::String(msg.to_string()));
    Json::Object(m)
}

fn send_html(writer: &mut TcpStream, html: &str) -> Result<(), String> {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    );
    writer.write_all(resp.as_bytes()).map_err(|e| e.to_string())
}

fn send_json(writer: &mut TcpStream, status: u16, json: &Json) -> Result<(), String> {
    let text = json.to_string();
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        status,
        reason,
        text.len(),
        text
    );
    writer.write_all(resp.as_bytes()).map_err(|e| e.to_string())
}

fn try_open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let _ = Command::new("xdg-open").arg(url).spawn();
}
