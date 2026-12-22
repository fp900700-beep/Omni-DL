# Omni-DL — 极简零依赖全协议 PC 下载器

基于纯 **Rust 标准库（0 外部 Crate 依赖）** 构建的轻量级单文件下载工具。内置暗色桌面 Web 管理界面与 CLI，编译体积小、启动快、离线可编译。

---

## 一、 协议支持矩阵

| 协议 / 格式 | 实现方式 | 说明 |
| :--- | :--- | :--- |
| **HTTP/1.1** | **纯 Rust 原生** | 多线程 `Range` 分片下载、`.omni.meta`/`.omni.part` 断点续传、重定向、Chunked 解码、`Content-Disposition` 文件名识别、动态令牌桶限速 |
| **HTTPS** | 调用系统内置 `curl` | Windows 10/11、Linux、macOS 均默认自带 `curl`，免携带 OpenSSL DLL |
| **FTP (RFC 959)** | **纯 Rust 原生** | `USER`/`PASS`/`TYPE I`/`SIZE`/`PASV`/`REST` 断点续传/`RETR` 完整实现 |
| **FTPS** | 调用系统内置 `curl` | 支持安全 TLS 传输与断点续传 |
| **SFTP** | 调用系统 OpenSSH `sftp` | Windows 10/11 默认自带 OpenSSH 客户端，也可回退至 `curl` |
| **Metalink (v3/v4)** | **纯 Rust 原生** | XML 清单解析、多镜像自动故障转移、内置纯 Rust **SHA-1 / SHA-256** 完整性校验 |
| **HLS / M3U8** | **纯 Rust 原生** | Master 最高码率自动选择、Media 分片并发下载重试与合并；检测加密流时安全提示不绕过；本机有 `ffmpeg` 时自动无损封装 MP4 |
| **BitTorrent / Magnet** | **纯 Rust 解析 + 可选 `aria2c`** | 原生 Bencode 编解码、`.torrent` 与 `info_hash` 计算、Hex/Base32 磁力解析、HTTP Tracker 探测；将 `aria2c` 放在同目录或 `PATH` 中可自动联动完成完整 DHT/uTP 群集下载 |

---

## 二、 快速使用

### 1. 桌面管理界面（默认模式）
直接双击 `omni-dl.exe`（或运行 `./omni-dl`），会自动启动本地管理界面并打开浏览器（仅监听 `127.0.0.1`）：
```bash
omni-dl                         # 默认端口 8989，保存目录 ./downloads
omni-dl ui --port 9000 -o D:\DL # 自定义端口和下载目录
omni-dl server --port 8989      # 不自动弹出浏览器
```

### 2. 命令行极速模式（CLI）
```bash
# 单任务下载（8 线程，限速 2048 KB/s）
omni-dl add http://example.com/archive.zip -o ./downloads -c 8 -l 2048

# 批量下载（每行一个地址，# 开头为注释）
omni-dl batch urls.txt -o ./downloads

# 离线解析种子 / Metalink / 磁力链接元数据
omni-dl parse movie.torrent
omni-dl parse "magnet:?xt=urn:btih:..."
omni-dl parse package.meta4

# 环境自检
omni-dl doctor
```

---

## 三、 编译为 Windows x64 单文件 `omni-dl.exe`

因为当前项目 **零外部依赖**，编译无需联网下载任何 Crate：

1. **方式 A：在 Windows 本机一键编译**
   - 安装 Rust（`https://rustup.rs`），双击运行 `scripts\build-windows.bat`，或执行：
     ```powershell
     .\scripts\build-windows.ps1
     ```
   - 产物会生成在项目根目录：`omni-dl.exe`。

2. **方式 B：GitHub Actions 自动构建**
   - 将整个 `omni-dl/` 目录推送到 GitHub 仓库后，会自动触发 `.github/workflows/build-windows.yml`，在 `Actions` 页面直接下载编译好的 `omni-dl.exe`。

3. **方式 C：Linux / macOS 本机编译**
   ```bash
   cargo build --release
   # 产物: target/release/omni-dl
   ```
   若 Linux 机器已安装 `mingw-w64` 和 Rust target `x86_64-pc-windows-gnu`，也可直接交叉编译：
   ```bash
   cargo build --release --target x86_64-pc-windows-gnu
   ```

---

## 四、 说明与边界
- 本工具仅用于常规合法下载场景，**不绕过加密/DRM/付费/访问控制**。
- 本机无 `aria2c` 时，BT / Magnet 支持完整的元数据解析、`info_hash` 计算与 HTTP Tracker 节点探测；如需公网 DHT/uTP 完整下载能力，请将 `aria2c.exe` 放在 `omni-dl.exe` 同目录即可无缝启用。
