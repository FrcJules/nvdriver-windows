<#
.SYNOPSIS
    Stages a clean-room Windows driver package (nvdriver_wddm.sys + nvdriver_wddm.inf)
    and optionally generates the catalog (.cat) and test-signs it when WDK inf2cat.exe
    and signtool.exe are installed.

.DESCRIPTION
    NEVER modifies host bcdedit, NEVER installs or loads the driver onto the host OS.
    With -StageHostUmdData, build a machine-local test package outside the
    repository using the installed signed UMD companions. Never distribute
    a package created in that mode. The default build is self-contained.
#>
[CmdletBinding()]
param(
    [string]$OutDir = "",
    [switch]$Sign,
    [switch]$StageHostUmdData,
    [string]$CertSubject = "CN=nvdriver-windows Test Signing",
    # Certificate store used by -Sign. LocalMachine (default) needs Administrator the first time,
    # to create the certificate. CurrentUser works without Administrator; use it from a normal,
    # non-elevated PowerShell (see tools\build_driver.ps1). Unless -CertSubject is given,
    # CurrentUser uses the subject of tools\test_sign.ps1 ("CN=nvdriver-windows Local Test
    # Signing"), so the two stores never hold different certificates with the same name.
    [ValidateSet("LocalMachine", "CurrentUser")]
    [string]$CertStore = "LocalMachine"
)
if ($CertStore -eq "CurrentUser" -and -not $PSBoundParameters.ContainsKey("CertSubject")) {
    $CertSubject = "CN=nvdriver-windows Local Test Signing"
}

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'umd_registry.ps1')
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    if ($StageHostUmdData) {
        $OutDir = Join-Path ([IO.Path]::GetTempPath()) ("nvdriver-local-" + [Guid]::NewGuid().ToString('N'))
    } else {
        $OutDir = Join-Path $RepoRoot "target\package"
    }
}

$SysPath = Join-Path $RepoRoot "target\wddm\nvdriver_wddm.sys"
$InfPath = Join-Path $RepoRoot "packaging\inf\nvdriver_wddm.inf"

if (-not (Test-Path $SysPath)) {
    throw "Missing $SysPath. Run tools\validate_all.ps1 first."
}
if (-not (Test-Path $InfPath)) {
    throw "Missing $InfPath."
}

# 621.01 nvapi64.dll resolves the active package rather than the path
# registered for D3D. Use the same locally installed branch for both ABIs.
function Find-LocalUmdPackage {
    $store = Join-Path $env:windir 'System32\DriverStore\FileRepository'
    $packages = Get-ChildItem "$store\nv*.inf_*\nvcubins.bin" -File -ErrorAction SilentlyContinue
    if (!$packages) { return }
    $loaders = @{
        'nvapi64.dll' = "$env:windir\System32\nvapi64.dll"
        'nvapi.dll' = "$env:windir\SysWOW64\nvapi.dll"
    }
    # Prefer the package whose two loader files are installed. A machine
    # can retain an older, pre-split branch across display driver updates.
    $hasSplit = $packages | Where-Object {
        Test-Path -LiteralPath (Join-Path $_.DirectoryName 'nvapi64_impl.dll')
    }
    foreach ($file in $packages) {
        $dir = $file.DirectoryName
        $split = (Test-Path "$dir\nvapi64_impl.dll") -or (Test-Path "$dir\nvapi_impl.dll")
        if ($hasSplit -and !$split) { continue }
        $files = @('nvcubins.bin')
        if ($split) {
            $files += 'nvapi64_impl.dll', 'nvapi_impl.dll'
            $matched = $true
            foreach ($name in $loaders.Keys) {
                $loader = $loaders[$name]
                if (!(Test-Path -LiteralPath $loader) -or !(Test-Path "$dir\$name") -or
                    (Get-FileHash -LiteralPath $loader).Hash -ne (Get-FileHash "$dir\$name").Hash) {
                    $matched = $false
                    break
                }
            }
            if (!$matched) { continue }
        }
        $valid = $true
        foreach ($name in $files + 'nvldumdx.dll') {
            $path = Join-Path $dir $name
            if (!(Test-Path -LiteralPath $path) -or
                (Get-AuthenticodeSignature -LiteralPath $path).Status -ne 'Valid') {
                $valid = $false
                break
            }
        }
        if ($valid) { return [pscustomobject]@{ Directory = $dir; Files = $files } }
    }
    throw 'Could not match signed local UMD companions to the installed NVAPI loaders.'
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).ProviderPath
$stagedInf = Join-Path $OutDir 'nvdriver_wddm.inf'
$companions = @('nvcubins.bin', 'nvapi64_impl.dll', 'nvapi_impl.dll')
$localUmd = $null
if ($StageHostUmdData) {
    if (($OutDir.TrimEnd('\') + '\').StartsWith(($RepoRoot + '\'), [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Use a private -OutDir outside the repository for local host files.'
    }
    $localUmd = Find-LocalUmdPackage
}

# Remove only files listed by the previous local staging run. Never carry
# machine-local data forward into a clean build reusing the directory.
foreach ($name in $companions) {
    $path = Join-Path $OutDir $name
    if (Test-Path -LiteralPath $path) {
        if (!(Test-Path -LiteralPath $stagedInf) -or
            !(Select-String -LiteralPath $stagedInf -Pattern ('^' + [regex]::Escape($name) + '$') -Quiet)) {
            throw "Unexpected file in staging directory $path"
        }
        Remove-Item -LiteralPath $path -Force
    }
}
Copy-Item -Force $SysPath (Join-Path $OutDir 'nvdriver_wddm.sys')
Copy-Item -Force $InfPath $stagedInf
if ($localUmd) {
    $hostUmdDir = $localUmd.Directory
    $txt = Get-Content -LiteralPath $stagedInf -Raw
    $source = 'nvdriver_wddm.sys = 1'
    $copy = 'nvdriver_wddm.sys'
    foreach ($name in $localUmd.Files) {
        $source += "`r`n$name = 1"
        $copy += "`r`n$name"
    }
    $txt = $txt -replace '(?m)^nvdriver_wddm\.sys = 1\r?$', $source
    $txt = $txt -replace '(?m)^nvdriver_wddm\.sys\r?$', $copy
    # Register every user-mode driver path (Direct3D, Vulkan, OpenGL, OpenCL; 64- and
    # 32-bit) from the one selected package. See tools\umd_registry.ps1.
    $umdValues = @(Get-NvUmdRegistryValues -UmdDir $hostUmdDir)
    if (!($umdValues | Where-Object { $_.Name -eq 'UserModeDriverName' })) {
        throw "No nvldumdx.dll in $hostUmdDir"
    }
    foreach ($name in Get-NvUmdRegistryNames) {
        $txt = [regex]::Replace($txt, '(?m)^HKR,,\s*' + [regex]::Escape($name) + '\s*,.*\r?\n', '')
    }
    $addReg = (ConvertTo-NvUmdInfAddReg -Values $umdValues) -join "`r`n"
    $anchor = [regex]'(?m)^(HKR,,\s*FeatureTestControl\s*,.*?)\r?$'
    if (!$anchor.IsMatch($txt)) { throw 'INF anchor FeatureTestControl not found' }
    $txt = $anchor.Replace($txt, { param($m) $m.Groups[1].Value + "`r`n" + $addReg }, 1)
    [IO.File]::WriteAllText($stagedInf, $txt)
    foreach ($name in $localUmd.Files) {
        $from = Join-Path $hostUmdDir $name
        $to = Join-Path $OutDir $name
        Copy-Item -LiteralPath $from -Destination $to
        if ((Get-FileHash $from).Hash -ne (Get-FileHash $to).Hash) { throw "Staging mismatch for $name" }
    }
    Write-Host "Machine-local package in $OutDir using $hostUmdDir. Do not redistribute."
} else {
    Write-Host "Staged clean-room package in $OutDir"
}
Get-FileHash (Join-Path $OutDir "nvdriver_wddm.sys") -Algorithm SHA256 | Format-List

$Inf2Cat = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin" -Recurse -Filter "inf2cat.exe" -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty FullName
$SignTool = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin" -Recurse -Filter "signtool.exe" -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match "x64" } |
    Select-Object -First 1 -ExpandProperty FullName

if ($Inf2Cat) {
    Write-Host "Running inf2cat: $Inf2Cat"
    & $Inf2Cat /driver:$OutDir /os:10_VB_X64 /verbose
    if ($LASTEXITCODE -ne 0) { throw "inf2cat failed ($LASTEXITCODE)" }
} else {
    Write-Warning "WDK inf2cat.exe not found (install WDK 10.0.26100.0 to generate nvdriver_wddm.cat)."
}

if ($Sign) {
    if (-not $SignTool) {
        throw "signtool.exe not found under Windows Kits."
    }
    $StorePath = "Cert:\$CertStore\My"
    $SignStoreArg = @()
    if ($CertStore -eq "LocalMachine") { $SignStoreArg = @("/sm") }
    $Cert = Get-ChildItem $StorePath -ErrorAction SilentlyContinue | Where-Object { $_.Subject -eq $CertSubject } | Select-Object -First 1
    if (-not $Cert) {
        Write-Host "Creating self-signed test certificate ($CertSubject) in $StorePath"
        $Cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $CertSubject -CertStoreLocation $StorePath -KeyExportPolicy Exportable
    }
    $CerPath = Join-Path $OutDir "nvdriver_wddm_test.cer"
    Export-Certificate -Cert $Cert -FilePath $CerPath -Force | Out-Null
    $Targets = @((Join-Path $OutDir "nvdriver_wddm.sys"))
    $CatPath = Join-Path $OutDir "nvdriver_wddm.cat"
    if (Test-Path $CatPath) { $Targets += $CatPath }
    foreach ($t in $Targets) {
        Write-Host "Test-signing $t"
        & $SignTool sign /v /fd SHA256 @SignStoreArg /s My /sha1 $Cert.Thumbprint $t
        if ($LASTEXITCODE -ne 0) { throw "signtool failed on $t ($LASTEXITCODE)" }
    }
}
