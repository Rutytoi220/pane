#Requires -Version 5.1
<#
.SYNOPSIS
    pane one-line installer for Windows.

.DESCRIPTION
    Downloads the latest pane-x86_64-pc-windows-msvc.zip release, verifies its
    SHA256, extracts pane.exe to %LOCALAPPDATA%\Programs\pane, adds that folder
    to the user PATH, and creates a Start Menu shortcut.

.EXAMPLE
    irm https://raw.githubusercontent.com/Rutytoi220/pane/main/install.ps1 | iex
#>
$ErrorActionPreference = 'Stop'

$Repo   = 'Rutytoi220/pane'
$Target = 'x86_64-pc-windows-msvc'
$Asset  = "pane-$Target.zip"

$InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\pane'
$ExePath    = Join-Path $InstallDir 'pane.exe'
$StartMenu  = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'

function Write-Step($msg) { Write-Host "==> $msg" -ForegroundColor Cyan }
function Write-Ok($msg)   { Write-Host "==> $msg" -ForegroundColor Green }
function Write-Warn2($msg){ Write-Host "==> $msg" -ForegroundColor Yellow }

Write-Step 'Resolving latest release...'
$release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" `
    -Headers @{ 'User-Agent' = 'pane-installer' }
$tag = $release.tag_name
if (-not $tag) { throw 'Could not resolve the latest release tag.' }
Write-Step "Latest release: $tag"

$base = "https://github.com/$Repo/releases/download/$tag/$Asset"
$tmp  = Join-Path $env:TEMP ("pane-install-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp -Force | Out-Null

try {
    $zip = Join-Path $tmp $Asset
    Write-Step "Downloading $Asset..."
    Invoke-WebRequest -Uri $base -OutFile $zip -UseBasicParsing

    # Verify SHA256 when the checksum asset is published.
    $shaFile = Join-Path $tmp "$Asset.sha256"
    $haveSha = $false
    try {
        Invoke-WebRequest -Uri "$base.sha256" -OutFile $shaFile -UseBasicParsing
        $haveSha = $true
    } catch {
        Write-Warn2 'Checksum asset unavailable, skipping verification.'
    }
    if ($haveSha) {
        $expected = ((Get-Content $shaFile -Raw).Trim() -split '\s+')[0].ToLower()
        $actual   = (Get-FileHash -Path $zip -Algorithm SHA256).Hash.ToLower()
        if ($expected -ne $actual) {
            throw "SHA256 mismatch: expected $expected, got $actual"
        }
        Write-Ok 'SHA256 verified.'
    }

    Write-Step 'Extracting...'
    Expand-Archive -Path $zip -DestinationPath $tmp -Force
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Copy-Item -Path (Join-Path $tmp 'pane.exe') -Destination $ExePath -Force

    # Persist install dir on the user PATH.
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not $userPath) { $userPath = '' }
    if (($userPath -split ';') -notcontains $InstallDir) {
        $newPath = if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Ok "Added $InstallDir to user PATH."
    }
    if (($env:Path -split ';') -notcontains $InstallDir) {
        $env:Path = "$env:Path;$InstallDir"
    }

    # Start Menu shortcut.
    $lnk = Join-Path $StartMenu 'pane.lnk'
    $ws = New-Object -ComObject WScript.Shell
    $sc = $ws.CreateShortcut($lnk)
    $sc.TargetPath = $ExePath
    $sc.WorkingDirectory = $InstallDir
    $sc.Description = 'pane remote workspace'
    $sc.Save()
    Write-Ok "Start Menu shortcut created: $lnk"

    Write-Host ''
    Write-Ok "pane installed to $ExePath"
    Write-Ok 'Restart your terminal, then run: pane user@host'
}
finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
