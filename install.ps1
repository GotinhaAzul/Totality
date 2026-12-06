<#
.SYNOPSIS
Install Totality for Windows from a release zip.

.DESCRIPTION
Downloads the x86_64-pc-windows-msvc release zip and SHA256SUMS, verifies the
SHA-256 checksum, and installs tot.exe and totality.exe under
%LOCALAPPDATA%\Programs\Totality. The user PATH is changed only when -AddToPath
is passed.

Windows PowerShell 5.1 and PowerShell 7 are supported. TLS 1.2 is required.

.PARAMETER Version
Release to install, for example 0.5.0 or v0.5.0. Default: latest.

.PARAMETER InstallDir
Install directory. Default: %LOCALAPPDATA%\Programs\Totality.

.PARAMETER Repo
GitHub owner/name. Default: GotinhaAzul/Totality.

.PARAMETER BaseUrl
Release download root. Default:
https://github.com/<repo>/releases/download

.PARAMETER SourceDir
Read the zip and SHA256SUMS from a local directory instead of downloading.
Used by the offline installer check.

.PARAMETER AddToPath
Append the install directory to the current user's PATH. The default leaves
PATH untouched.

.PARAMETER RequireSignature
Fail unless tot.exe carries a valid Authenticode signature. Without this
switch an unsigned binary is installed with a warning after the checksum
matches.

.PARAMETER NoExtras
Do not install the PowerShell completion script (tot.ps1).

.EXAMPLE
.\install.ps1

.EXAMPLE
.\install.ps1 -Version 0.5.0 -AddToPath
#>
[CmdletBinding()]
param(
    [string]$Version,
    [string]$InstallDir,
    [string]$Repo,
    [string]$BaseUrl,
    [string]$SourceDir,
    [switch]$AddToPath,
    [switch]$RequireSignature,
    [switch]$NoExtras
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# Windows PowerShell 5.1 defaults to SSL 3.0/TLS 1.0 for Invoke-WebRequest on
# older builds. Require TLS 1.2 for every download.
$currentProtocol = [Net.ServicePointManager]::SecurityProtocol
[Net.ServicePointManager]::SecurityProtocol =
    $currentProtocol -bor [Net.SecurityProtocolType]::Tls12

function Fail([string]$Message) {
    [Console]::Error.WriteLine("error: $Message")
    exit 1
}

function Note([string]$Message) {
    Write-Host $Message
}

if (-not [Environment]::Is64BitProcess) {
    Fail 'run the 64-bit PowerShell (Windows PowerShell 5.1 or PowerShell 7); the release binary is x86_64'
}
$architecture = $env:PROCESSOR_ARCHITECTURE
if ($architecture -ne 'AMD64' -and $architecture -ne 'ARM64') {
    Fail "unsupported processor architecture '$architecture'; the release zip is x86_64 and runs on x64 Windows or ARM64 Windows under emulation"
}

$target = 'x86_64-pc-windows-msvc'

if (-not $Repo) {
    if ($env:TOT_REPO) { $Repo = $env:TOT_REPO }
    elseif ($env:LH_REPO) { $Repo = $env:LH_REPO }
    else { $Repo = 'GotinhaAzul/Totality' }
}

if (-not $Version) {
    if ($env:TOT_VERSION) { $Version = $env:TOT_VERSION }
    elseif ($env:LH_VERSION) { $Version = $env:LH_VERSION }
    else { $Version = 'latest' }
}
$Version = $Version.Trim()
$Version = $Version -replace '^[vV]', ''
if ($Version -ne 'latest' -and $Version -notmatch '^[0-9A-Za-z._-]+$') {
    Fail "invalid version '$Version'"
}

if (-not $InstallDir) {
    if ($env:TOT_INSTALL_DIR) { $InstallDir = $env:TOT_INSTALL_DIR }
    elseif ($env:LH_INSTALL_DIR) { $InstallDir = $env:LH_INSTALL_DIR }
    elseif ($env:LOCALAPPDATA) { $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\Totality' }
    else {
        $base = [Environment]::GetFolderPath('LocalApplicationData')
        if (-not $base) { Fail 'cannot resolve %LOCALAPPDATA%; pass -InstallDir' }
        $InstallDir = Join-Path $base 'Programs\Totality'
    }
}
$InstallDir = [IO.Path]::GetFullPath($InstallDir)

if (-not $BaseUrl) {
    if ($env:TOT_INSTALL_BASE_URL) { $BaseUrl = $env:TOT_INSTALL_BASE_URL }
    elseif ($env:LH_INSTALL_BASE_URL) { $BaseUrl = $env:LH_INSTALL_BASE_URL }
    else { $BaseUrl = "https://github.com/$Repo/releases/download" }
}
$BaseUrl = $BaseUrl.TrimEnd('/')

if (-not $SourceDir) {
    if ($env:TOT_INSTALL_SOURCE_DIR) { $SourceDir = $env:TOT_INSTALL_SOURCE_DIR }
    elseif ($env:LH_INSTALL_SOURCE_DIR) { $SourceDir = $env:LH_INSTALL_SOURCE_DIR }
}

if (-not $SourceDir) {
    if ($Version -eq 'latest') {
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" `
            -Headers @{ 'User-Agent' = 'totality-install' } -UseBasicParsing
        $tag = [string]$release.tag_name
        if (-not $tag) {
            Fail "cannot resolve the latest release from GitHub; pass -Version with a release such as 0.5.0"
        }
        $Version = $tag -replace '^[vV]', ''
        if ($Version -notmatch '^[0-9A-Za-z._-]+$') {
            Fail "invalid version '$Version' from GitHub"
        }
    }
}
elseif ($Version -eq 'latest') {
    $resolved = Join-Path $SourceDir 'VERSION'
    if (Test-Path -LiteralPath $resolved -PathType Leaf) {
        $Version = ((Get-Content -LiteralPath $resolved -Raw).Trim() -replace '^[vV]', '')
    }
    else {
        Fail 'set -Version (or TOT_VERSION) when installing from a local directory'
    }
}

$artifact = "tot-v$Version-$target.zip"
$temp = Join-Path ([IO.Path]::GetTempPath()) ('tot-install-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $temp | Out-Null

function Fetch([string]$Name, [string]$Destination) {
    if ($SourceDir) {
        $source = Join-Path $SourceDir $Name
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            Fail "missing $Name in $SourceDir"
        }
        Copy-Item -LiteralPath $source -Destination $Destination -Force
        return
    }
    $url = "$BaseUrl/v$Version/$Name"
    try {
        Invoke-WebRequest -Uri $url -OutFile $Destination -UseBasicParsing
    }
    catch {
        Fail "cannot download ${Name} for version ${Version}: $($_.Exception.Message)"
    }
}

try {
    $zip = Join-Path $temp $artifact
    $sums = Join-Path $temp 'SHA256SUMS'

    Note "Totality $Version for $target"
    Fetch 'SHA256SUMS' $sums
    Fetch $artifact $zip

    $expected = $null
    foreach ($line in Get-Content -LiteralPath $sums) {
        if ($line -match '^([0-9A-Fa-f]{64})\s+\*?(.+?)\s*$') {
            $hash = $Matches[1]
            $name = $Matches[2]
            if ($name -eq $artifact) {
                $expected = $hash.ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        Fail "no checksum for $artifact in SHA256SUMS; refusing to install"
    }

    $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($expected -ne $actual) {
        Fail "checksum mismatch for ${artifact}: expected $expected, got $actual. The download was corrupted or tampered with; nothing was installed."
    }

    $stage = Join-Path $temp 'stage'
    Expand-Archive -LiteralPath $zip -DestinationPath $stage -Force
    $binary = Join-Path $stage 'tot.exe'
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
        Fail "$artifact does not contain tot.exe"
    }

    $signature = Get-AuthenticodeSignature -LiteralPath $binary
    if ($signature.Status -eq 'Valid') {
        Note "Authenticode signature verified: $($signature.SignerCertificate.Subject)"
    }
    elseif ($signature.Status -eq 'HashMismatch') {
        Fail 'tot.exe has an Authenticode signature that does not match its contents; refusing to install'
    }
    elseif ($RequireSignature) {
        Fail "tot.exe is not Authenticode-signed (status $($signature.Status)); rerun without -RequireSignature to accept a checksum-only release"
    }
    else {
        Write-Warning "tot.exe is not Authenticode-signed (status $($signature.Status)); the SHA-256 checksum was verified."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $tot = Join-Path $InstallDir 'tot.exe'
    Copy-Item -LiteralPath $binary -Destination $tot -Force
    Copy-Item -LiteralPath $binary -Destination (Join-Path $InstallDir 'totality.exe') -Force

    $completion = Join-Path $stage 'completions\tot.ps1'
    if (-not $NoExtras -and (Test-Path -LiteralPath $completion -PathType Leaf)) {
        Copy-Item -LiteralPath $completion -Destination (Join-Path $InstallDir 'tot.ps1') -Force
    }

    Note "installed $tot"

    if ($AddToPath) {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (-not $userPath) { $userPath = '' }
        $wanted = $InstallDir.TrimEnd('\')
        $present = $false
        foreach ($entry in ($userPath -split ';')) {
            if ([string]::Equals($entry.Trim().TrimEnd('\'), $wanted, [StringComparison]::OrdinalIgnoreCase)) {
                $present = $true
                break
            }
        }
        if (-not $present) {
            if ($userPath.Trim()) {
                $newPath = $userPath.TrimEnd(';') + ';' + $InstallDir
            }
            else {
                $newPath = $InstallDir
            }
            [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
            Note "added $InstallDir to the user PATH; open a new terminal to use it"
        }
        if (-not ($env:Path -split ';' | Where-Object {
                    [string]::Equals($_.Trim().TrimEnd('\'), $wanted, [StringComparison]::OrdinalIgnoreCase)
                })) {
            $env:Path = "$env:Path;$InstallDir"
        }
    }
    else {
        Note "add $InstallDir to your PATH (or rerun with -AddToPath) to run tot from a new shell"
    }

    & $tot --version
    if ($LASTEXITCODE -ne 0) {
        Fail "installed tot.exe but 'tot --version' failed with exit code $LASTEXITCODE"
    }

    if (-not $NoExtras -and (Test-Path -LiteralPath (Join-Path $InstallDir 'tot.ps1'))) {
        Note "for PowerShell completion, add this line to your profile: . `"$InstallDir\tot.ps1`""
    }
}
finally {
    Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue
}
