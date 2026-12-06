<#
.SYNOPSIS
Remove a Totality install that install.ps1 created.

.DESCRIPTION
Removes tot.exe, totality.exe, and tot.ps1 from the install directory, drops
the directory from the current user's PATH, and optionally removes the
config/data directories. Windows PowerShell 5.1 and PowerShell 7 are
supported.

.PARAMETER InstallDir
Install directory. Default: %LOCALAPPDATA%\Programs\Totality.

.PARAMETER RemoveData
Also remove %APPDATA%\totality (config) and %LOCALAPPDATA%\totality (data,
sessions, evidence). The pre-0.3 localharness directories are left alone.

.PARAMETER KeepPath
Leave the user PATH unchanged.

.PARAMETER Yes
Do not ask for confirmation. For scripts.

.EXAMPLE
.\uninstall.ps1

.EXAMPLE
.\uninstall.ps1 -RemoveData -Yes
#>
[CmdletBinding()]
param(
    [string]$InstallDir,
    [switch]$RemoveData,
    [switch]$KeepPath,
    [switch]$Yes
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

function Fail([string]$Message) {
    [Console]::Error.WriteLine("error: $Message")
    exit 1
}

function Note([string]$Message) {
    Write-Host $Message
}

function Confirm([string]$Question) {
    if ($Yes) { return $true }
    $answer = Read-Host "$Question [y/N]"
    return ($answer.Trim().ToLowerInvariant() -eq 'y' -or $answer.Trim().ToLowerInvariant() -eq 'yes')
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

if (-not (Confirm "Remove Totality from $InstallDir?")) {
    Note 'cancelled'
    exit 1
}

$removed = @()
foreach ($name in @('tot.exe', 'totality.exe', 'tot.ps1')) {
    $path = Join-Path $InstallDir $name
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        Remove-Item -LiteralPath $path -Force
        $removed += $path
        Note "removed $path"
    }
}

if (-not $KeepPath) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($userPath) {
        $wanted = $InstallDir.TrimEnd('\')
        $kept = @()
        $changed = $false
        foreach ($entry in ($userPath -split ';')) {
            if ($entry -and [string]::Equals($entry.Trim().TrimEnd('\'), $wanted, [StringComparison]::OrdinalIgnoreCase)) {
                $changed = $true
            }
            else {
                $kept += $entry
            }
        }
        if ($changed) {
            [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
            Note "removed $InstallDir from the user PATH"
        }
    }
}

if (Test-Path -LiteralPath $InstallDir -PathType Container) {
    $left = @(Get-ChildItem -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue)
    if ($left.Count -eq 0) {
        Remove-Item -LiteralPath $InstallDir -Force
        Note "removed $InstallDir"
    }
    elseif ($removed.Count -eq 0) {
        Note "nothing to remove in $InstallDir"
    }
    else {
        Note "left $InstallDir in place because it still contains other files"
    }
}

if ($RemoveData) {
    $roots = @()
    if ($env:APPDATA) { $roots += Join-Path $env:APPDATA 'totality' }
    if ($env:LOCALAPPDATA) { $roots += Join-Path $env:LOCALAPPDATA 'totality' }
    foreach ($root in $roots) {
        if (Test-Path -LiteralPath $root -PathType Container) {
            if (Confirm "Also delete $root and everything under it?") {
                Remove-Item -LiteralPath $root -Recurse -Force
                Note "removed $root"
            }
            else {
                Note "kept $root"
            }
        }
    }
    Note 'pre-0.3 %APPDATA%\localharness and %LOCALAPPDATA%\localharness were left alone'
}

Note 'uninstalled Totality'
