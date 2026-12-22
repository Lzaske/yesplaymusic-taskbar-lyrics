# 打包 YPM 插件 zip：先构建渲染端，再组装 dist\yesplaymusic-taskbar-lyrics-v{version}.zip
# zip 结构 = 插件目录本体（plugin.json 在根部 + renderer/lyric-relay.exe）
# 注意：用 .NET ZipArchive 显式写正斜杠条目名（Compress-Archive 会写反斜杠，不合 ZIP 规范）
param(
    # CI 已在外部完成编译时跳过 build.ps1
    [switch]$SkipBuild
)
$ErrorActionPreference = "Stop"
$root = $PSScriptRoot

# 校验 plugin.json：YesPlayMusic 3.2+ 用 Go encoding/json 解析清单，带 UTF-8 BOM
# 会被判为无效 JSON（invalid character 'ï'），导致无法导入或加载，所以这里强制无 BOM。
$manifestPath = Join-Path $root "plugin.json"
$manifestBytes = [System.IO.File]::ReadAllBytes($manifestPath)
if ($manifestBytes.Length -ge 3 -and $manifestBytes[0] -eq 0xEF -and $manifestBytes[1] -eq 0xBB -and $manifestBytes[2] -eq 0xBF) {
    throw "plugin.json must be UTF-8 without BOM (YesPlayMusic 3.2+ rejects a BOM)"
}
try {
    $manifestText = [System.Text.UTF8Encoding]::new($false, $true).GetString($manifestBytes)
    $manifest = $manifestText | ConvertFrom-Json
} catch {
    throw "plugin.json is not valid UTF-8 JSON: $($_.Exception.Message)"
}
if (-not $manifest.id -or -not $manifest.name -or -not $manifest.version -or -not $manifest.main) {
    throw "plugin.json is missing required fields (id/name/version/main)"
}
if ($manifest.id -notmatch '^[a-z0-9][a-z0-9._-]{0,63}$') {
    throw "plugin.json has invalid id: $($manifest.id)"
}
if (-not (Test-Path -LiteralPath (Join-Path $root $manifest.main) -PathType Leaf)) {
    throw "plugin.json main file not found: $($manifest.main)"
}
if ($manifest.icon -and -not (Test-Path -LiteralPath (Join-Path $root $manifest.icon) -PathType Leaf)) {
    throw "plugin.json icon file not found: $($manifest.icon)"
}

if (-not $SkipBuild) {
    & (Join-Path $root "build.ps1")
}
$exe = Join-Path $root "renderer\lyric-relay.exe"
if (-not (Test-Path $exe)) { Write-Error "缺少 $exe，请先运行 build.ps1"; exit 1 }

$ver = $manifest.version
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
