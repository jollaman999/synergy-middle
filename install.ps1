# Installs synergy-middle for the current user on Windows.
# Run from the unpacked release archive:
#   powershell -ExecutionPolicy Bypass -File install.ps1
#   powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall
# The program goes to %LOCALAPPDATA%\Programs\synergy-middle, starts at login
# (HKCU Run key) and gets a "synergy-middle settings" Start menu shortcut.
# -Uninstall removes all of that but keeps %APPDATA%\synergy-middle\config.yaml.
param(
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'

# The example is written for Linux; on Windows the Synergy client shares
# the clipboard itself and the relay refuses clipboard: true.
function Convert-ToFixedConfig([string]$Text) {
    $out = foreach ($line in ($Text -split "`r?`n")) {
        if ($line -match '^\s*clipboard\s*:') {
            'clipboard: false'
            continue
        }
        if ($line -match '^\s*(min|max)_polling_rate\s*:') {
            continue
        }
        if ($line -match '^\s*mode\s*:') {
            'mode: fixed'
            continue
        }
        $line
    }
    return ($out -join "`n")
}

function Test-Running {
    $procs = Get-Process -Name 'synergy-middle' -ErrorAction SilentlyContinue
    foreach ($p in $procs) {
        if ($p.Path -and ($p.Path -ieq $Exe)) {
            return $true
        }
    }
    return $false
}

function Find-Source([string[]]$Candidates) {
    foreach ($c in $Candidates) {
        $path = Join-Path $PSScriptRoot $c
        if (Test-Path -LiteralPath $path -PathType Leaf) {
            return $path
        }
    }
    return $null
}

if ($MyInvocation.InvocationName -eq '.') {
    return
}

$InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\synergy-middle'
$Exe = Join-Path $InstallDir 'synergy-middle.exe'
$Ico = Join-Path $InstallDir 'synergy-middle.ico'
$ConfDir = Join-Path $env:APPDATA 'synergy-middle'
$Conf = Join-Path $ConfDir 'config.yaml'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunName = 'synergy-middle'
$Shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'synergy-middle settings.lnk'

if (Test-Running) {
    Write-Host "synergy-middle is running from $Exe."
    Write-Host 'Quit it from its tray icon, then run this script again.'
    exit 1
}

if ($Uninstall) {
    Remove-ItemProperty -Path $RunKey -Name $RunName -ErrorAction SilentlyContinue
    foreach ($path in @($Shortcut, $Exe, $Ico)) {
        if (Test-Path -LiteralPath $path) {
            Remove-Item -LiteralPath $path
            Write-Host "removed $path"
        }
    }
    if ((Test-Path -LiteralPath $InstallDir) -and -not (Get-ChildItem -LiteralPath $InstallDir -Force)) {
        Remove-Item -LiteralPath $InstallDir
    }
    Write-Host "kept $Conf"
    exit 0
}

$src = Find-Source @('synergy-middle.exe', 'target\x86_64-pc-windows-gnu\release\synergy-middle.exe', 'target\release\synergy-middle.exe')
if (-not $src) {
    Write-Error 'synergy-middle.exe not found next to install.ps1'
}
$example = Find-Source @('config.example.yaml', 'contrib\config.example.yaml')
if (-not $example) {
    Write-Error 'config.example.yaml not found next to install.ps1'
}
$iconSrc = Find-Source @('synergy-middle.ico', 'contrib\synergy-middle.ico')
if (-not $iconSrc) {
    Write-Error 'synergy-middle.ico not found next to install.ps1'
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -LiteralPath $src -Destination $Exe -Force
Write-Host "installed $Exe"
Copy-Item -LiteralPath $iconSrc -Destination $Ico -Force
Write-Host "installed $Ico"

if (Test-Path -LiteralPath $Conf) {
    Write-Host "kept existing $Conf"
} else {
    New-Item -ItemType Directory -Force -Path $ConfDir | Out-Null
    $text = Convert-ToFixedConfig ([IO.File]::ReadAllText($example))
    [IO.File]::WriteAllText($Conf, $text, (New-Object Text.UTF8Encoding $false))
    Write-Host "created $Conf"
}

if (-not (Test-Path -LiteralPath $RunKey)) {
    New-Item -Path $RunKey | Out-Null
}
Set-ItemProperty -Path $RunKey -Name $RunName -Value ('"' + $Exe + '"')
Write-Host "starts at login ($RunKey\$RunName)"

$shell = New-Object -ComObject WScript.Shell
$lnk = $shell.CreateShortcut($Shortcut)
$lnk.TargetPath = $Exe
$lnk.Arguments = '--settings'
$lnk.WorkingDirectory = $InstallDir
$lnk.IconLocation = "$Ico,0"
$lnk.Description = 'Set the Synergy server and polling rate for synergy-middle'
$lnk.Save()
Write-Host "installed $Shortcut"

Write-Host ''
Write-Host 'Next:'
Write-Host '  1. open "synergy-middle settings" from the Start menu and set the Synergy server'
Write-Host "  2. start it now: Start-Process '$Exe'"
Write-Host '  3. set the server address in your Synergy client to 127.0.0.1'
