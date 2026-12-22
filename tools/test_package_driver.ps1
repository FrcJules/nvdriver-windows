<#
    Offline packaging regression. Requires a validated SYS, matching locally
    installed NVIDIA split NVAPI loaders, and WDK Inf2Cat. Does not install.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$packager = Join-Path $PSScriptRoot 'package_driver.ps1'
$stage = Join-Path ([IO.Path]::GetTempPath()) ("nvdriver-check-" + [Guid]::NewGuid().ToString('N'))
$names = @('nvcubins.bin', 'nvapi64_impl.dll', 'nvapi_impl.dll')

function Test-StagingResult([bool]$UseHostFiles) {
    & $packager -OutDir $stage -StageHostUmdData:$UseHostFiles
    $inf = Get-Content -Raw -LiteralPath (Join-Path $stage 'nvdriver_wddm.inf')
    if ($inf -notmatch '(?m)^DefaultDestDir\s*=\s*13\s*$') { throw 'Expected DriverStore destination' }
    if (!(Test-Path -LiteralPath (Join-Path $stage 'nvdriver_wddm.cat'))) { throw 'Missing catalog' }
    $copy = [regex]::Match($inf, '(?ms)^\[NvDriver_KMD_CopyFiles\]\s*(.*?)(?=^\[)').Groups[1].Value
    $disks = [regex]::Match($inf, '(?ms)^\[SourceDisksFiles\]\s*(.*?)(?=^\[)').Groups[1].Value
    if ($UseHostFiles) {
        $umd = [regex]::Match($inf, '(?im)^HKR,,\s*UserModeDriverName,\s*[^,]+,\s*"([^"]+\\nvldumdx\.dll)"').Groups[1].Value
        if (!$umd -or !(Test-Path -LiteralPath $umd)) { throw 'Missing host UMD selection' }
        $folder = Split-Path -Parent $umd
        # Every registered user-mode path comes from the one selected package: a Vulkan,
        # OpenCL or 32-bit path left to an older package breaks when Windows deletes it.
        $paths = [regex]::Matches($inf, '(?i)"([^"]*\\DriverStore\\FileRepository\\[^"]+)"') |
            ForEach-Object { $_.Groups[1].Value -split ',' }
        foreach ($path in $paths) {
            if ((Split-Path -Parent $path) -ne $folder) { throw "UMD path outside selected package: $path" }
            if (!(Test-Path -LiteralPath $path)) { throw "Registered UMD file missing: $path" }
        }
        foreach ($pair in @(@('VulkanDriverName', 'nv-vk64.json'), @('UserModeDriverNameWoW', 'nvldumd.dll'),
                            @('OpenCLDriverName', 'nvopencl64.dll'), @('OpenGLDriverName', 'nvoglv64.dll'))) {
            $expected = Test-Path -LiteralPath (Join-Path $folder $pair[1])
            $present = $inf -match ('(?im)^HKR,,\s*' + $pair[0] + '\s*,')
            if ($expected -ne $present) { throw "INF registration mismatch for $($pair[0])" }
        }
    }
    foreach ($name in $names) {
        $file = Join-Path $stage $name
        $item = [regex]::Escape($name)
        if ($UseHostFiles) {
            if (!(Test-Path -LiteralPath $file)) { throw "Missing active-package companion $name" }
            if ([regex]::Matches($disks, "(?m)^$item\s*=\s*1\s*$").Count -ne 1 -or
                [regex]::Matches($copy, "(?m)^$item\s*$").Count -ne 1) { throw "INF entry mismatch for $name" }
            if ((Get-FileHash $file).Hash -ne (Get-FileHash (Join-Path $folder $name)).Hash) {
                throw "Companion differs from selected package for $name"
            }
        } elseif ((Test-Path -LiteralPath $file) -or $inf -match $item) {
            throw "Host companion leaked into clean package $name"
        }
    }
    if (!$UseHostFiles -and $inf -match 'FileRepository\\') { throw 'Host path in clean package' }
    foreach ($loader in 'nvapi64.dll', 'nvapi.dll') {
        if (Test-Path -LiteralPath (Join-Path $stage $loader)) { throw 'Do not stage system loaders' }
    }
}

New-Item -ItemType Directory -Path $stage -ErrorAction Stop | Out-Null
try {
    Test-StagingResult $false
    Test-StagingResult $true
    Test-StagingResult $true
    Test-StagingResult $false
    Write-Host 'PASS package isolation, selected companions and clean restaging'
} finally {
    Remove-Item -LiteralPath $stage -Force -Recurse
}
