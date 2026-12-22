# Omni-DL Windows x64 一键编译脚本（零外部依赖，离线可编译）
$ErrorActionPreference = "Stop"

Write-Host "==> 正在检查 Rust 工具链..." -ForegroundColor Cyan
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Error "未检测到 cargo，请先从 https://rustup.rs 安装 Rust（默认 MSVC 工具链即可）。"
}

$Root = Split-Path -Parent $PSScriptRoot
Push-Location $Root
try {
    Write-Host "==> 开始 Release 优化编译（单文件 omni-dl.exe）..." -ForegroundColor Cyan
    cargo build --release --target x86_64-pc-windows-msvc
    $Exe = Join-Path $Root "target\x86_64-pc-windows-msvc\release\omni-dl.exe"
    $Out = Join-Path $Root "omni-dl.exe"
    Copy-Item $Exe $Out -Force
    $SizeMB = [math]::Round((Get-Item $Out).Length / 1MB, 2)
    Write-Host "==> 编译成功: $Out ($SizeMB MB)" -ForegroundColor Green
    Write-Host "    双击 omni-dl.exe 即可启动桌面 Web 管理界面。" -ForegroundColor Green
} finally {
    Pop-Location
}
