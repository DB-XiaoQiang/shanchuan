param(
    [ValidateSet("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")]
    [string]$Target = "x86_64-pc-windows-msvc"
)

$ErrorActionPreference = "Stop"
$RustRoot = Split-Path -Parent $PSScriptRoot
$DistRoot = Join-Path $RustRoot "dist"
$OutDir = Join-Path $DistRoot $Target
$ExePath = Join-Path $RustRoot "target\$Target\release\Shanchuan.exe"
$ArchLabel = if ($Target -eq "aarch64-pc-windows-msvc") { "win-arm64" } else { "win-x64" }
$ZipPath = Join-Path $DistRoot "Shanchuan-rust-$ArchLabel.zip"

Push-Location $RustRoot
try {
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { throw "Rust 测试失败。" }

    cargo build --release --target $Target --bin Shanchuan
    if ($LASTEXITCODE -ne 0) { throw "Windows Rust 发布构建失败。" }

    if (Test-Path $OutDir) { Remove-Item $OutDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    Copy-Item $ExePath (Join-Path $OutDir "Shanchuan.exe") -Force

    if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
    Compress-Archive -Path (Join-Path $OutDir "Shanchuan.exe") -DestinationPath $ZipPath -CompressionLevel Optimal

    $SizeMB = [Math]::Round((Get-Item (Join-Path $OutDir "Shanchuan.exe")).Length / 1MB, 2)
    $ZipMB = [Math]::Round((Get-Item $ZipPath).Length / 1MB, 2)
    Write-Host "发布完成：$OutDir\Shanchuan.exe ($SizeMB MB)，便携包：$ZipPath ($ZipMB MB)"
}
finally {
    Pop-Location
}
