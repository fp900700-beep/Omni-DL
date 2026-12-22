mod hash;
mod json;
mod manager;
mod protocols;
mod types;
mod url;
mod web;

use crate::manager::DownloadManager;
use crate::types::{format_bytes, which_tool, DownloadOptions, TaskControl};
use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        run_ui(&[], true);
        return;
    }

    match args[0].as_str() {
        "ui" => run_ui(&args[1..], true),
        "server" => run_ui(&args[1..], false),
        "add" => run_add(&args[1..]),
        "batch" => run_batch(&args[1..]),
        "parse" => run_parse(&args[1..]),
        "doctor" => run_doctor(),
        "version" | "-v" | "--version" => println!("omni-dl {}", env!("CARGO_PKG_VERSION")),
        "help" | "-h" | "--help" => print_help(),
        other if other.contains("://") || other.starts_with("magnet:?") => {
            run_add(&args);
        }
        other => {
            eprintln!("未知命令: {}", other);
            print_help();
            process::exit(1);
        }
    }
}

fn run_ui(args: &[String], open_browser: bool) {
    let port = get_flag_val(args, "--port")
        .or_else(|| get_flag_val(args, "-p"))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(8989);
    let out_dir = get_flag_val(args, "--dir")
        .or_else(|| get_flag_val(args, "-o"))
        .map(PathBuf::from)
        .unwrap_or_else(default_download_dir);
    let conns = get_flag_val(args, "-c")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(8);
    let rate_bps = get_flag_val(args, "-l")
        .and_then(|s| s.parse::<u64>().ok())
        .map(|kb| kb * 1024)
        .unwrap_or(0);

    let mgr = DownloadManager::new(out_dir, conns, rate_bps);
    if let Err(e) = web::serve(mgr, port, open_browser) {
        eprintln!("启动失败: {}", e);
        process::exit(1);
    }
}

fn run_add(args: &[String]) {
    let Some(target) = args.iter().find(|a| !a.starts_with('-')) else {
        eprintln!("用法: omni-dl add <URL|磁力|本地.torrent/.metalink> [-o 目录] [-n 文件名] [-c 线程数] [-l 限速KB/s]");
        process::exit(1);
    };
    let opts = parse_dl_opts(args);
    if let Err(e) = execute_cli_download(target, &opts) {
        eprintln!("下载失败: {}", e);
        process::exit(1);
    }
}

fn run_batch(args: &[String]) {
    let Some(list_path) = args.iter().find(|a| !a.starts_with('-')) else {
        eprintln!("用法: omni-dl batch <urls.txt> [-o 目录] [-c 线程数] [-l 限速KB/s]");
        process::exit(1);
    };
    let content = fs::read_to_string(list_path).unwrap_or_else(|e| {
        eprintln!("无法读取批量清单 {}: {}", list_path, e);
        process::exit(1);
    });
    let opts = parse_dl_opts(args);
    let urls: Vec<&str> = content
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if urls.is_empty() {
        eprintln!("批量清单为空");
        process::exit(1);
    }
    let mut failed = 0usize;
    for (idx, u) in urls.iter().enumerate() {
        println!("[{}/{}] {}", idx + 1, urls.len(), u);
        if let Err(e) = execute_cli_download(u, &opts) {
            eprintln!("  -> 失败: {}", e);
            failed += 1;
        }
    }
    if failed > 0 {
        eprintln!("批量任务完成，其中 {} 个失败。", failed);
        process::exit(1);
    }
    println!("批量任务全部完成（共 {} 个）。", urls.len());
}

fn execute_cli_download(target: &str, opts: &DownloadOptions) -> Result<(), String> {
    let ctrl = TaskControl::new(opts.max_bytes_per_sec);
    let ctrl_mon = std::sync::Arc::clone(&ctrl);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_mon = std::sync::Arc::clone(&done);

    let monitor = thread::spawn(move || {
        while !done_mon.load(Ordering::Relaxed) {
            let dl = ctrl_mon.downloaded.load(Ordering::Relaxed);
            let total = ctrl_mon.total.load(Ordering::Relaxed);
            let spd = ctrl_mon.speed_bps.load(Ordering::Relaxed);
            if total > 0 && total >= dl {
                let pct = (dl as f64 / total as f64) * 100.0;
                eprint!("\r  进度: {:5.1}% ({} / {})  速率: {}/s   ", pct, format_bytes(dl), format_bytes(total), format_bytes(spd));
            } else if dl > 0 {
                eprint!("\r  已下载: {}  速率: {}/s   ", format_bytes(dl), format_bytes(spd));
            }
            thread::sleep(Duration::from_millis(200));
        }
    });

    let res = protocols::dispatch(target, opts, &ctrl);
    done.store(true, Ordering::Relaxed);
    let _ = monitor.join();
    eprintln!();

    match res {
        Ok(out) => {
            println!("  完成: {} -> {} ({})", out.message, out.save_path.display(), format_bytes(out.bytes));
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn run_parse(args: &[String]) {
    let Some(target) = args.first() else {
        eprintln!("用法: omni-dl parse <file.torrent|file.metalink|magnet:...>");
        process::exit(1);
    };
    match web::inspect_source(target) {
        Ok(j) => println!("{}", j),
        Err(e) => {
            eprintln!("解析失败: {}", e);
            process::exit(1);
        }
    }
}

fn run_doctor() {
    println!("omni-dl {} 环境自检:", env!("CARGO_PKG_VERSION"));
    println!("  [内置] HTTP/1.1 多线程分片 & 断点续传");
    println!("  [内置] FTP (RFC 959 PASV / REST)");
    println!("  [内置] Metalink v3/v4 XML + SHA-1/SHA-256 校验");
    println!("  [内置] HLS / M3U8 主/媒体列表并发下载与合并");
    println!("  [内置] BitTorrent Bencode / .torrent / Magnet 解析 + HTTP Tracker");
    println!(
        "  [{}] curl   (HTTPS / FTPS 传输)",
        if which_tool("curl").is_some() { "就绪" } else { "缺失" }
    );
    println!(
        "  [{}] sftp   (SFTP 安全传输)",
        if which_tool("sftp").is_some() { "就绪" } else { "缺失" }
    );
    println!(
        "  [{}] aria2c (可选：完整 BT/DHT/uTP 群集下载)",
        if which_tool("aria2c").is_some() { "就绪" } else { "缺失" }
    );
    println!(
        "  [{}] ffmpeg (可选：HLS 无损封装 MP4)",
        if which_tool("ffmpeg").is_some() { "就绪" } else { "缺失" }
    );
}

fn parse_dl_opts(args: &[String]) -> DownloadOptions {
    let out_dir = get_flag_val(args, "-o")
        .or_else(|| get_flag_val(args, "--dir"))
        .map(PathBuf::from)
        .unwrap_or_else(default_download_dir);
    let file_name = get_flag_val(args, "-n").or_else(|| get_flag_val(args, "--name"));
    let connections = get_flag_val(args, "-c")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(8);
    let max_bytes_per_sec = get_flag_val(args, "-l")
        .and_then(|s| s.parse::<u64>().ok())
        .map(|kb| kb * 1024)
        .unwrap_or(0);
    DownloadOptions {
        out_dir,
        file_name,
        connections,
        max_bytes_per_sec,
        ..DownloadOptions::default()
    }
}

fn get_flag_val(args: &[String], flag: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{}=", flag)) {
            return Some(rest.to_string());
        }
        i += 1;
    }
    None
}

fn default_download_dir() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("downloads")
}

fn print_help() {
    println!(
        r#"omni-dl {} — 极简零依赖全协议 PC 下载器

用法:
  omni-dl                                 启动本地桌面 Web 界面并自动打开浏览器
  omni-dl ui [--port 8989] [-o 目录]      启动桌面 Web 界面
  omni-dl server [--port 8989] [-o 目录]  仅启动 Web 界面与 API（不弹浏览器）
  omni-dl add <URL|文件> [选项]           命令行单任务下载
  omni-dl batch <urls.txt> [选项]         命令行批量下载
  omni-dl parse <torrent|metalink|magnet> 解析种子 / Metalink / 磁力元数据
  omni-dl doctor                          检查系统可选组件（curl/sftp/aria2c/ffmpeg）

选项:
  -o, --dir <路径>    下载保存目录（默认 ./downloads）
  -n, --name <文件名> 自定义输出文件名
  -c <数量>           并发分片线程数（默认 8，范围 1–32）
  -l <KB/s>           限速阈值，0 为不限速"#,
        env!("CARGO_PKG_VERSION")
    );
}
