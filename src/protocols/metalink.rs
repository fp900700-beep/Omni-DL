//! Pure-Rust Metalink v3 / v4 XML parser with automatic mirror failover
//! and SHA-1 / SHA-256 integrity verification.

use crate::hash::{sha1_file_hex, sha256_file_hex};
use crate::protocols::{ftp, http, DownloadOutcome};
use crate::types::{DownloadOptions, TaskControl};
use crate::url::sanitize_filename;
use std::fs;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct MetalinkFile {
    pub name: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub sha1: Option<String>,
    pub mirrors: Vec<String>,
}

pub fn parse_xml(xml: &str) -> Result<Vec<MetalinkFile>, String> {
    let mut files = Vec::new();
    let mut cursor = xml;
    while let Some(start) = cursor.find("<file") {
        let after_start = &cursor[start..];
        let tag_end = after_start
            .find('>')
            .ok_or_else(|| "Metalink XML <file> 标签未闭合".to_string())?;
        let open_tag = &after_start[..tag_end];
        let name = extract_attr(open_tag, "name")
            .map(|s| sanitize_filename(&s))
            .unwrap_or_else(|| "metalink_download.bin".to_string());

        let body_start = &after_start[tag_end + 1..];
        let end = body_start
            .find("</file>")
            .ok_or_else(|| "Metalink XML 缺少 </file>".to_string())?;
        let body = &body_start[..end];

        let size = extract_tag_text(body, "size").and_then(|s| s.trim().parse::<u64>().ok());
        let mut sha256 = None;
        let mut sha1 = None;
        let mut hcur = body;
        while let Some(hs) = hcur.find("<hash") {
            let ha = &hcur[hs..];
            let Some(he) = ha.find('>') else { break };
            let hopen = &ha[..he];
            let htype = extract_attr(hopen, "type").unwrap_or_default().to_ascii_lowercase();
            let hrest = &ha[he + 1..];
            let Some(hclose) = hrest.find("</hash>") else { break };
            let hval = hrest[..hclose].trim().to_ascii_lowercase();
            match htype.as_str() {
                "sha-256" | "sha256" => sha256 = Some(hval),
                "sha-1" | "sha1" => sha1 = Some(hval),
                _ => {}
            }
            hcur = &hrest[hclose + 7..];
        }

        let mut mirrors = Vec::new();
        let mut ucur = body;
        while let Some(us) = ucur.find("<url") {
            let ua = &ucur[us..];
            let Some(ue) = ua.find('>') else { break };
            let urest = &ua[ue + 1..];
            let Some(uclose) = urest.find("</url>") else { break };
            let mirror = unescape_xml(urest[..uclose].trim());
            if mirror.contains("://") {
                mirrors.push(mirror);
            }
            ucur = &urest[uclose + 6..];
        }

        if !mirrors.is_empty() {
            files.push(MetalinkFile {
                name,
                size,
                sha256,
                sha1,
                mirrors,
            });
        }
        cursor = &body_start[end + 7..];
    }

    if files.is_empty() {
        return Err("Metalink 文件中未找到可用下载镜像".to_string());
    }
    Ok(files)
}

pub fn download(
    source: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    ctrl.set_message("正在解析 Metalink 镜像清单…");
    let xml = if source.contains("://") {
        let (_, bytes) = http::fetch_bytes(source, opts)?;
        String::from_utf8(bytes).map_err(|_| "Metalink 文件不是有效的 UTF-8 XML".to_string())?
    } else {
        fs::read_to_string(Path::new(source))
            .map_err(|e| format!("读取本地 Metalink 失败: {}", e))?
    };

    let entries = parse_xml(&xml)?;
    let first = &entries[0];
    let mut last_err = String::new();

    for (idx, mirror) in first.mirrors.iter().enumerate() {
        if ctrl.is_interrupted() {
            return Err("任务已中断".to_string());
        }
        ctrl.set_message(format!(
            "Metalink 镜像 {}/{} 下载中…",
            idx + 1,
            first.mirrors.len()
        ));
        let mut child_opts = opts.clone();
        child_opts.file_name = Some(opts.file_name.clone().unwrap_or_else(|| first.name.clone()));

        let res = if mirror.starts_with("ftp://") {
            ftp::download_ftp(mirror, &child_opts, ctrl)
        } else if mirror.starts_with("ftps://") {
            ftp::download_ftps(mirror, &child_opts, ctrl)
        } else if mirror.starts_with("sftp://") {
            ftp::download_sftp(mirror, &child_opts, ctrl)
        } else {
            http::download(mirror, &child_opts, ctrl)
        };

        match res {
            Ok(mut outcome) => {
                if opts.verify_hash {
                    if let Some(expected) = &first.sha256 {
                        ctrl.set_message("正在校验 SHA-256 完整性…");
                        let actual = sha256_file_hex(&outcome.save_path)?;
                        if actual != *expected {
                            last_err = format!("镜像 {} SHA-256 校验不匹配（期望 {}，实际 {}）", mirror, expected, actual);
                            continue;
                        }
                        outcome.message = format!("Metalink 下载完成（SHA-256 校验通过，镜像 #{}）", idx + 1);
                    } else if let Some(expected) = &first.sha1 {
                        ctrl.set_message("正在校验 SHA-1 完整性…");
                        let actual = sha1_file_hex(&outcome.save_path)?;
                        if actual != *expected {
                            last_err = format!("镜像 {} SHA-1 校验不匹配", mirror);
                            continue;
                        }
                        outcome.message = format!("Metalink 下载完成（SHA-1 校验通过，镜像 #{}）", idx + 1);
                    }
                }
                return Ok(outcome);
            }
            Err(e) => {
                last_err = e;
            }
        }
    }

    Err(format!("Metalink 所有镜像均失败，最后错误: {}", last_err))
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{}=\"", name);
    let idx = tag.find(&needle)?;
    let rest = &tag[idx + needle.len()..];
    let end = rest.find('"')?;
    Some(unescape_xml(&rest[..end]))
}

fn extract_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(unescape_xml(&xml[start..end]))
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}
