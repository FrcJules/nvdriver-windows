<#
.SYNOPSIS
    Builds and test-signs the consumer Windows Installer (.msi) for nvdriver-windows.
#>
[CmdletBinding()]
param(
    [string]$Version = "0.3.0",
    [string]$PkgDir = "",
    [string]$OutMsi = "",
    [string]$CertThumbprint = "79C3D85E73F49167B12C12177BBB24FE9DA85C58",
    [switch]$SkipSign
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$MsiSrcDir = Join-Path $RepoRoot "packaging\msi"

if ([string]::IsNullOrWhiteSpace($PkgDir)) {
    $PkgDir = Join-Path $RepoRoot "target\release\pkg"
}
if ([string]::IsNullOrWhiteSpace($OutMsi)) {
    $OutMsi = Join-Path $RepoRoot "target\release\nvdriver-windows-v$Version-win64.msi"
}

foreach ($req in @("nvdriver_wddm.sys", "nvdriver_wddm.inf", "nvdriver_wddm.cat", "nvdriver_wddm_test.cer", "install_driver.ps1", "umd_registry.ps1", "README.md")) {
    $p = Join-Path $PkgDir $req
    if (-not (Test-Path $p)) {
        throw "Missing required clean-room file in $PkgDir : $req"
    }
}

$WixBin = @(
    "C:\Program Files (x86)\WiX Toolset v3.14\bin",
    "C:\Program Files (x86)\WiX Toolset v3.11\bin"
) | Where-Object { Test-Path (Join-Path $_ "candle.exe") } | Select-Object -First 1

if (-not $WixBin) {
    throw "WiX Toolset v3 (candle.exe / light.exe) not found. Install via: choco install wixtoolset -y"
}

$Candle = Join-Path $WixBin "candle.exe"
$Light = Join-Path $WixBin "light.exe"
$WxsPath = Join-Path $MsiSrcDir "nvdriver_wddm.wxs"
$ObjDir = Join-Path $RepoRoot "target\release\msi_obj"
New-Item -ItemType Directory -Force -Path $ObjDir | Out-Null
$WixObj = Join-Path $ObjDir "nvdriver_wddm.wixobj"

Write-Host "==> Compiling WiX source ($WxsPath)..." -ForegroundColor Cyan
& $Candle -nologo -arch x64 `
    -dProductVersion="$Version" `
    -dPkgDir="$PkgDir" `
    -dMsiSrcDir="$MsiSrcDir" `
    -ext WixUtilExtension `
    -out "$WixObj" `
    "$WxsPath"
if ($LASTEXITCODE -ne 0) { throw "candle.exe failed ($LASTEXITCODE)" }

Write-Host "==> Linking MSI ($OutMsi)..." -ForegroundColor Cyan
& $Light -nologo `
    -ext WixUIExtension `
    -ext WixUtilExtension `
    -cultures:en-US `
    -out "$OutMsi" `
    "$WixObj"
if ($LASTEXITCODE -ne 0) { throw "light.exe failed ($LASTEXITCODE)" }

if (-not $SkipSign) {
    $SignTool = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin" -Recurse -Filter "signtool.exe" -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match "x64" } | Select-Object -First 1 -ExpandProperty FullName
    if (-not $SignTool) { throw "signtool.exe not found under Windows Kits 10." }
    Write-Host "==> Signing MSI ($OutMsi)..." -ForegroundColor Cyan
    & $SignTool sign /v /fd SHA256 /sm /s My /sha1 $CertThumbprint /d "nvdriver-windows v$Version Installer" "$OutMsi"
    if ($LASTEXITCODE -ne 0) { throw "signtool failed on MSI ($LASTEXITCODE)" }
    & $SignTool verify /pa "$OutMsi"
    if ($LASTEXITCODE -ne 0) { throw "signtool verify failed on MSI ($LASTEXITCODE)" }
}

$item = Get-Item $OutMsi
$hash = (Get-FileHash $OutMsi -Algorithm SHA256).Hash.ToLower()
Write-Host "==> Built MSI: $($item.FullName) ($($item.Length) bytes, SHA-256: $hash)" -ForegroundColor Green
