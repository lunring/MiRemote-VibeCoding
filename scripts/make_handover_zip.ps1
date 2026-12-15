# 生成"交接压缩包"：NSIS 安装程序 + 使用说明.html + 先读我.txt
# 同事电脑无法访问 GitHub，交接包经微信/内网传输，内容全部离线可用。
#
# 用法（在仓库根目录）：
#   powershell -ExecutionPolicy Bypass -File scripts/make_handover_zip.ps1          # 只打包（需已构建）
#   powershell -ExecutionPolicy Bypass -File scripts/make_handover_zip.ps1 -Build   # 先 npm run tauri:build 再打包
#
# 注意：若更新了 docs/colleague-setup-guide.md，请同步更新 colleague-setup-guide.html 后再打包。
param([switch]$Build)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.IO.Compression.FileSystem

$root = Split-Path -Parent $PSScriptRoot

if ($Build) {
  Push-Location $root
  try {
    # 重映射编译期路径，防止把本机用户名/目录编进二进制（panic 消息会嵌入依赖库源码路径）
    $env:RUSTFLAGS = ("--remap-path-prefix={0}=CARGO_HOME --remap-path-prefix={1}=." -f `
      (Join-Path $env:USERPROFILE ".cargo"), $root)
    npm run tauri:build; if ($LASTEXITCODE -ne 0) { throw "npm run tauri:build 失败（exit $LASTEXITCODE）" }
  }
  finally { Pop-Location }
}

$nsisDir = Join-Path $root "src-tauri\target\release\bundle\nsis"
$setup = Get-ChildItem $nsisDir -Filter "*-setup.exe" -ErrorAction SilentlyContinue |
  Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $setup) { throw "未找到 NSIS 安装包（$nsisDir\*-setup.exe）。先运行：-Build" }

$guide = Join-Path $root "docs\colleague-setup-guide.html"
if (-not (Test-Path $guide)) { throw "缺少 $guide" }

$version = (Get-Content (Join-Path $root "package.json") -Raw | ConvertFrom-Json).version
$outDir  = Join-Path $root "handover"
$stage   = Join-Path $outDir "stage"
New-Item -ItemType Directory -Force -Path $stage | Out-Null
if (Test-Path "$stage\*") { Remove-Item "$stage\*" -Recurse -Force }

Copy-Item $setup.FullName (Join-Path $stage ("安装程序_" + $setup.Name))
Copy-Item $guide          (Join-Path $stage "使用说明.html")
Set-Content -Path (Join-Path $stage "先读我.txt") -Encoding UTF8 -Value @(
  "MiRemote-VibeCoding 交接包 v$version",
  "",
  "三步开始：",
  "  1. 双击「使用说明.html」通读一遍（重点：第三节安装前检查）",
  "  2. 运行 安装程序_*-setup.exe",
  "  3. 按说明第五节装驱动、配置微信输入法语音输入",
  "",
  "驱动已内置，全程可离线；遇到问题先看说明末尾「常见问题」，再联系部署人。"
)

$out = Join-Path $outDir ("MiRemote-VibeCoding-交接包-v{0}.zip" -f $version)
if (Test-Path $out) { Remove-Item $out -Force }
# 用 .NET 直接建 zip 并显式以 UTF-8 写条目名，避免 Compress-Archive 中文文件名乱码
[System.IO.Compression.ZipFile]::CreateFromDirectory($stage, $out, [System.IO.Compression.CompressionLevel]::Optimal, $false, [System.Text.Encoding]::UTF8)
Remove-Item $stage -Recurse -Force

Write-Host "已生成 $out"
Write-Host ("包含 {0} 个文件，共 {1:N1} MB" -f `
  ([System.IO.Compression.ZipFile]::OpenRead($out).Entries.Count), `
  ((Get-Item $out).Length / 1MB))
