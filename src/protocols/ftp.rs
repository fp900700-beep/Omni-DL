//! Pure-Rust RFC 959 FTP downloader (PASV, SIZE, REST resume, RETR)
//! plus OS-native adapters for FTPS (`curl`) and SFTP (`sftp`/`curl`).

use crate::protocols::http::download_via_curl;
use crate::protocols::DownloadOutcome;
use crate::types::{which_tool, DownloadOptions, TaskControl};
use crate::url::{sanitize_filename, ParsedUrl};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);

pub fn download_ftp(
    raw_url: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("无法创建下载目录: {}", e))?;

    let parsed = ParsedUrl::parse(raw_url)?;
    let file_name = opts
        .file_name
        .as_deref()
        .map(sanitize_filename)
        .or_else(|| parsed.file_name())
        .unwrap_or_else(|| "ftp_download.bin".to_string());
    let save_path = opts.out_dir.join(&file_name);
    let part_path = opts.out_dir.join(format!("{}.omni.part", file_name));
    ctrl.set_output(&file_name, &save_path.to_string_lossy());
    ctrl.set_message("正在连接 FTP 服务器…");

    let addr = format!("{}:{}", parsed.host, parsed.port);
    let sock_addr = addr
        .to_socket_addrs()
        .map_err(|e| format!("FTP 主机解析失败 ({}): {}", addr, e))?
        .next()
        .ok_or_else(|| format!("FTP 主机不可达: {}", addr))?;
    let stream = TcpStream::connect_timeout(&sock_addr, TIMEOUT)
        .map_err(|e| format!("FTP 连接失败: {}", e))?;
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));

    let mut write_stream = stream.try_clone().map_err(|e| format!("FTP 句柄复制失败: {}", e))?;
    let mut reader = BufReader::new(stream);

    let (code, msg) = read_reply(&mut reader)?;
    if code != 220 {
        return Err(format!("FTP 欢迎消息异常: {} {}", code, msg));
    }

    let user = parsed.username.as_deref().unwrap_or("anonymous");
    let pass = parsed.password.as_deref().unwrap_or("omni-dl@example.local");
    let (c, m) = send_cmd(&mut write_stream, &mut reader, &format!("USER {}", user))?;
    if c == 331 {
        let (c2, m2) = send_cmd(&mut write_stream, &mut reader, &format!("PASS {}", pass))?;
        if c2 != 230 {
            return Err(format!("FTP 登录失败: {} {}", c2, m2));
        }
    } else if c != 230 {
        return Err(format!("FTP USER 失败: {} {}", c, m));
    }

    let (c, m) = send_cmd(&mut write_stream, &mut reader, "TYPE I")?;
    if c != 200 {
        return Err(format!("FTP 切换二进制模式失败: {} {}", c, m));
    }

    // Query remote size (optional)
    let remote_size = match send_cmd(&mut write_stream, &mut reader, &format!("SIZE {}", parsed.path)) {
        Ok((213, sm)) => sm.trim().parse::<u64>().ok(),
        _ => None,
    };
    if let Some(total) = remote_size {
        ctrl.total.store(total, Ordering::Relaxed);
    }

    // Check local partial file for resume
    let existing = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
    if let Some(total) = remote_size {
        if existing >= total && total > 0 {
            if save_path.exists() {
                let _ = fs::remove_file(&save_path);
            }
            fs::rename(&part_path, &save_path).map_err(|e| format!("重命名文件失败: {}", e))?;
            ctrl.downloaded.store(total, Ordering::Relaxed);
            let _ = send_cmd(&mut write_stream, &mut reader, "QUIT");
            return Ok(DownloadOutcome {
                file_name,
                save_path,
                bytes: total,
                message: "FTP 文件已完整续传".to_string(),
            });
        }
    }

    let (pc, pm) = send_cmd(&mut write_stream, &mut reader, "PASV")?;
    if pc != 227 {
        return Err(format!("FTP PASV 被动模式失败: {} {}", pc, pm));
    }
    let data_addr = parse_pasv_addr(&pm)?;
    let mut data_stream = TcpStream::connect(&data_addr)
        .map_err(|e| format!("FTP 数据通道连接失败 ({}): {}", data_addr, e))?;
    let _ = data_stream.set_read_timeout(Some(TIMEOUT));

    let resumed = if existing > 0 {
        match send_cmd(&mut write_stream, &mut reader, &format!("REST {}", existing)) {
            Ok((350, _)) => true,
            _ => false,
        }
    } else {
        false
    };

    let (rc, rm) = send_cmd(&mut write_stream, &mut reader, &format!("RETR {}", parsed.path))?;
    if rc != 150 && rc != 125 {
        return Err(format!("FTP RETR 失败: {} {}", rc, rm));
    }

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(!resumed)
        .append(resumed)
        .open(&part_path)
        .map_err(|e| format!("无法打开 FTP 临时文件: {}", e))?;

    let mut written = if resumed { existing } else { 0 };
    ctrl.downloaded.store(written, Ordering::Relaxed);
    ctrl.set_message(if resumed {
        "FTP 断点续传下载中…"
    } else {
        "FTP 下载中…"
    });

    let mut buf = [0u8; 32 * 1024];
    loop {
        if ctrl.is_interrupted() {
            let _ = data_stream.shutdown(std::net::Shutdown::Both);
            return Err(if ctrl.canceled.load(Ordering::Relaxed) {
                "任务已取消".to_string()
            } else {
                "任务已暂停".to_string()
            });
        }
        let n = data_stream
            .read(&mut buf)
            .map_err(|e| format!("读取 FTP 数据流失败: {}", e))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("写入 FTP 文件失败: {}", e))?;
        written += n as u64;
        ctrl.record_bytes(n as u64);
    }
    drop(file);
    drop(data_stream);

    let (fc, fm) = read_reply(&mut reader)?;
    if fc != 226 && fc != 250 {
        return Err(format!("FTP 传输结束异常: {} {}", fc, fm));
    }
    let _ = send_cmd(&mut write_stream, &mut reader, "QUIT");

    if save_path.exists() {
        let _ = fs::remove_file(&save_path);
    }
    fs::rename(&part_path, &save_path).map_err(|e| format!("重命名文件失败: {}", e))?;
    ctrl.total.store(written, Ordering::Relaxed);

    Ok(DownloadOutcome {
        file_name,
        save_path,
        bytes: written,
        message: "FTP 原生引擎下载完成".to_string(),
    })
}

pub fn download_ftps(
    raw_url: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    download_via_curl(raw_url, opts, ctrl, "FTPS")
}

pub fn download_sftp(
    raw_url: &str,
    opts: &DownloadOptions,
    ctrl: &Arc<TaskControl>,
) -> Result<DownloadOutcome, String> {
    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("无法创建下载目录: {}", e))?;

    let parsed = ParsedUrl::parse(raw_url)?;
    let file_name = opts
        .file_name
        .as_deref()
        .map(sanitize_filename)
        .or_else(|| parsed.file_name())
        .unwrap_or_else(|| "sftp_download.bin".to_string());
    let save_path: PathBuf = opts.out_dir.join(&file_name);
    ctrl.set_output(&file_name, &save_path.to_string_lossy());
    ctrl.set_message("正在通过系统 OpenSSH (sftp) 下载…");

    // Prefer OpenSSH `sftp` (built into Windows 10/11 & Linux); fallback to `curl` if built with libssh2.
    if let Some(sftp_bin) = which_tool("sftp") {
        let target = match &parsed.username {
            Some(u) => format!("{}@{}", u, parsed.host),
            None => parsed.host.clone(),
        };
        let mut cmd = Command::new(sftp_bin);
        cmd.arg("-b")
            .arg("-")
            .arg("-P")
            .arg(parsed.port.to_string())
            .arg(target)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| format!("启动 sftp 失败: {}", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            let remote = parsed.path.replace('"', "\\\"");
            let local = save_path.to_string_lossy().replace('"', "\\\"");
            let _ = writeln!(stdin, "get \"{}\" \"{}\"", remote, local);
            let _ = writeln!(stdin, "bye");
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("执行 sftp 失败: {}", e))?;
        if !out.status.success() {
            return Err(format!(
                "SFTP 下载失败（请确认 SSH 密钥/免密配置可用）: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let bytes = fs::metadata(&save_path).map(|m| m.len()).unwrap_or(0);
        ctrl.downloaded.store(bytes, Ordering::Relaxed);
        ctrl.total.store(bytes, Ordering::Relaxed);
        return Ok(DownloadOutcome {
            file_name,
            save_path,
            bytes,
            message: "SFTP 下载完成".to_string(),
        });
    }

    download_via_curl(raw_url, opts, ctrl, "SFTP")
}

fn send_cmd(
    stream: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    cmd: &str,
) -> Result<(u16, String), String> {
    let wire = format!("{}\r\n", cmd);
    stream
        .write_all(wire.as_bytes())
        .map_err(|e| format!("发送 FTP 命令失败 ({}): {}", cmd, e))?;
    read_reply(reader)
}

fn read_reply(reader: &mut BufReader<TcpStream>) -> Result<(u16, String), String> {
    let mut first = String::new();
    reader
        .read_line(&mut first)
        .map_err(|e| format!("读取 FTP 响应失败: {}", e))?;
    if first.len() < 3 {
        return Err(format!("FTP 响应过短: {}", first.trim()));
    }
    let code = first[..3]
        .parse::<u16>()
        .map_err(|_| format!("无效 FTP 状态码: {}", first.trim()))?;
    let mut text = first[3..].trim_start_matches(['-', ' ']).trim().to_string();

    // Multi-line FTP reply: ends with "<code> "
    if first.as_bytes().get(3) == Some(&b'-') {
        let end_prefix = format!("{:03} ", code);
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("读取 FTP 多行响应失败: {}", e))?;
            if n == 0 {
                break;
            }
            if line.starts_with(&end_prefix) {
                text = line[4..].trim().to_string();
                break;
            }
        }
    }
    Ok((code, text))
}

fn parse_pasv_addr(reply: &str) -> Result<String, String> {
    let start = reply
        .find('(')
        .ok_or_else(|| format!("无法解析 PASV 地址: {}", reply))?;
    let end = reply[start..]
        .find(')')
        .ok_or_else(|| format!("无法解析 PASV 地址: {}", reply))?
        + start;
    let nums: Vec<u16> = reply[start + 1..end]
        .split(',')
        .filter_map(|s| s.trim().parse::<u16>().ok())
        .collect();
    if nums.len() != 6 {
        return Err(format!("PASV 数字个数异常: {}", reply));
    }
    let port = nums[4] * 256 + nums[5];
    Ok(format!("{}.{}.{}.{}:{}", nums[0], nums[1], nums[2], nums[3], port))
}
