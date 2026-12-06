# 构建渲染端：编译 Rust -> renderer\lyric-relay.exe
# 工具链解析顺序：PATH 中的 cargo -> 仓库内 .toolchain -> 上级目录 .toolchain（开发机便携工具链）
$ErrorActionPreference = "Stop"
$root = $PSScriptRoot

$cargo = $null
if (Get-Command cargo -ErrorAction SilentlyContinue) {
    $cargo = "cargo"
} else {
    foreach ($dir in @($root, (Split-Path $root -Parent))) {
        $c = Join-Path $dir ".toolchain\cargo\bin\cargo.exe"
        if (Test-Path $c) {
            $env:RUSTUP_HOME = Join-Path $dir ".toolchain\rustup"
            $env:CARGO_HOME = Join-Path $dir ".toolchain\cargo"
            $cargo = $c
            break
        }
    }
}
if (-not $cargo) {
    Write-Error "未找到 cargo：请安装 Rust 工具链，或将便携工具链放在 .toolchain/ 目录"
    exit 1
}

Push-Location (Join-Path $root "renderer")
try {
    $env:RUSTFLAGS = "-C target-feature=+crt-static"
    $exe = $null
    & $cargo build --release --target x86_64-pc-windows-gnu
    if ($LASTEXITCODE -eq 0) {
        $exe = "target\x86_64-pc-windows-gnu\release\lyric-relay.exe"
    } else {
        Write-Host "gnu 目标编译失败，改用默认目标重试..."
        $env:RUSTFLAGS = ""
        & $cargo build --release
        if ($LASTEXITCODE -ne 0) { Write-Error "cargo build 失败"; exit 1 }
        $exe = "target\release\lyric-relay.exe"
    }
    Copy-Item $exe "lyric-relay.exe" -Force
    Write-Host "OK: renderer\lyric-relay.exe"
    Get-Item "lyric-relay.exe" | Select-Object Name, Length
} finally {
    Pop-Location
}
