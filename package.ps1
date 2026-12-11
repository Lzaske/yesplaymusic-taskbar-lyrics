# 打包 YPM 插件 zip：先构建渲染端，再组装 dist\yesplaymusic-taskbar-lyrics-v{version}.zip
# zip 结构 = 插件目录本体（plugin.json 在根部 + renderer/lyric-relay.exe）
# 注意：用 .NET ZipArchive 显式写正斜杠条目名（Compress-Archive 会写反斜杠，不合 ZIP 规范）
param(
    # CI 已在外部完成编译时跳过 build.ps1
    [switch]$SkipBuild
)
$ErrorActionPreference = "Stop"
$root = $PSScriptRoot

if (-not $SkipBuild) {
    & (Join-Path $root "build.ps1")
}
$exe = Join-Path $root "renderer\lyric-relay.exe"
if (-not (Test-Path $exe)) { Write-Error "缺少 $exe，请先运行 build.ps1"; exit 1 }

$ver = ([System.IO.File]::ReadAllText((Join-Path $root "plugin.json"), [System.Text.Encoding]::UTF8) | ConvertFrom-Json).version
$dist = Join-Path $root "dist"
$zip = Join-Path $dist "yesplaymusic-taskbar-lyrics-v$ver.zip"
New-Item -ItemType Directory -Force -Path $dist | Out-Null
if (Test-Path $zip) { Remove-Item $zip -Force }

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

function Add-ZipEntry {
    param($Arch, [string]$SrcPath, [string]$EntryName)
    $entry = $Arch.CreateEntry($EntryName, [System.IO.Compression.CompressionLevel]::Optimal)
    $es = $entry.Open()
    try {
        $bytes = [System.IO.File]::ReadAllBytes($SrcPath)
        $es.Write($bytes, 0, $bytes.Length)
    } finally { $es.Dispose() }
}

$arch = [System.IO.Compression.ZipFile]::Open($zip, [System.IO.Compression.ZipArchiveMode]::Create)
try {
    Add-ZipEntry $arch (Join-Path $root "plugin.json") "plugin.json"
    Add-ZipEntry $arch (Join-Path $root "index.js") "index.js"
    Add-ZipEntry $arch (Join-Path $root "icon.png") "icon.png"
    Add-ZipEntry $arch $exe "renderer/lyric-relay.exe"
} finally { $arch.Dispose() }

Write-Host "OK: $zip"
Get-Item $zip | Select-Object Name, Length
