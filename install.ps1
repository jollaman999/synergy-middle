# Installs synergy-middle for the current user on Windows.
# Run from the unpacked release archive:
#   powershell -ExecutionPolicy Bypass -File install.ps1
#   powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall
#   powershell -ExecutionPolicy Bypass -File install.ps1 -Purge
# The program goes to %LOCALAPPDATA%\Programs\synergy-middle, starts at login
# (HKCU Run key) and gets a "synergy-middle" Start menu shortcut.
# -Uninstall stops it and removes all of that with its log and state in
# %LOCALAPPDATA%\synergy-middle, and asks whether to delete
# %APPDATA%\synergy-middle\config.yaml too (kept when nobody can answer).
# -Purge does the same and deletes the config file without asking.
param(
    [switch]$Uninstall,
    [switch]$Purge
)

$ErrorActionPreference = 'Stop'

# The example is written for Linux; on Windows the Synergy client shares
# the clipboard itself and the relay refuses clipboard: true.
function Convert-ToWindowsConfig([string]$Text) {
    $out = foreach ($line in ($Text -split "`r?`n")) {
        if ($line -match '^\s*clipboard\s*:') {
            'clipboard: false'
            continue
        }
        $line
    }
    return ($out -join "`n")
}

# The relay and its settings or info windows started from the installed copy.
function Get-Installed {
    @(Get-Process -Name 'synergy-middle' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and ($_.Path -ieq $Exe) })
}

function Test-Running {
    return (Get-Installed).Count -gt 0
}

# True when the config file should go: always with -Purge, else when the
# answer is yes. Nobody to ask (input redirected) keeps it.
function Test-DeleteConfig {
    if ($Purge) {
        return $true
    }
    if (-not [Environment]::UserInteractive -or [Console]::IsInputRedirected) {
        return $false
    }
    $answer = Read-Host "Also delete the config file $Conf? [y/N]"
    return ($answer -match '^\s*(y|yes)\s*$')
}

# Stops the processes $Ids and gives the ones it stopped. One it cannot
# stop (another user's, say) is named and the uninstall goes on; what that
# one holds is then left and named by Remove-Path.
function Stop-Installed([int[]]$Ids) {
    $stopped = @()
    foreach ($id in $Ids) {
        try {
            Stop-Process -Id $id -Force -ErrorAction Stop
            $stopped += $id
        } catch {
            Write-Host "could not stop synergy-middle (process ${id}): $($_.Exception.Message)"
        }
    }
    if ($stopped.Count -gt 0) {
        Wait-Process -Id $stopped -Timeout 10 -ErrorAction SilentlyContinue
        Write-Host ("stopped synergy-middle (" + ($stopped -join ' ') + ")")
    }
    return $stopped
}

# Removes $Path and says so. What cannot go (in use, locked) is named and
# kept in $Left, and the uninstall goes on, as the program's own does.
function Remove-Path([string]$Path, [string]$Note = '', [switch]$Recurse) {
    try {
        Remove-Item -LiteralPath $Path -Recurse:$Recurse -Force -ErrorAction Stop
    } catch {
        Write-Host "could not remove ${Path}: $($_.Exception.Message)"
        $script:Left += $Path
        return $false
    }
    Write-Host "removed $Path$Note"
    return $true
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
$Shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'synergy-middle.lnk'
# The shortcut's name before 0.4.3, which opened the settings window.
$OldShortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'synergy-middle settings.lnk'
$StateDir = Join-Path $env:LOCALAPPDATA 'synergy-middle'

if ($Uninstall -or $Purge) {
    $Left = @()
    Remove-ItemProperty -Path $RunKey -Name $RunName -ErrorAction SilentlyContinue
    Stop-Installed @(Get-Installed | ForEach-Object { $_.Id }) | Out-Null
    foreach ($path in @($Shortcut, $OldShortcut, $Exe, $Ico)) {
        if (Test-Path -LiteralPath $path) {
            Remove-Path $path | Out-Null
        }
    }
    if ((Test-Path -LiteralPath $InstallDir) -and -not (Get-ChildItem -LiteralPath $InstallDir -Force)) {
        Remove-Item -LiteralPath $InstallDir -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $StateDir) {
        Remove-Path $StateDir ' (log, status, recorded traces)' -Recurse | Out-Null
    }
    if (Test-Path -LiteralPath $Conf) {
        if (Test-DeleteConfig) {
            if ((Remove-Path $Conf) -and -not (Get-ChildItem -LiteralPath $ConfDir -Force)) {
                Remove-Item -LiteralPath $ConfDir -ErrorAction SilentlyContinue
            }
        } else {
            Write-Host "kept $Conf"
        }
    }
    if ($Left.Count -gt 0) {
        Write-Host ''
        Write-Host 'Left in place: in use, by a synergy-middle started from another folder, say.'
        Write-Host 'Quit it from its tray icon and run this script again to remove:'
        $Left | ForEach-Object { Write-Host "  $_" }
        exit 1
    }
    exit 0
}

if (Test-Running) {
    Write-Host "synergy-middle is running from $Exe."
    Write-Host 'Quit it from its tray icon, then run this script again.'
    exit 1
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
    $text = Convert-ToWindowsConfig ([IO.File]::ReadAllText($example))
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
$lnk.WorkingDirectory = $InstallDir
$lnk.IconLocation = "$Ico,0"
$lnk.Description = 'Use Synergy with your high-end, high polling rate mouse'
$lnk.Save()
Remove-Item -LiteralPath $OldShortcut -ErrorAction SilentlyContinue
Write-Host "installed $Shortcut"

Write-Host ''
Write-Host 'Next:'
Write-Host '  1. start it now: open "synergy-middle" from the Start menu'
Write-Host '  2. open it again (or its tray icon) for the settings; set the Synergy server'
Write-Host '  3. set the server address in your Synergy client to 127.0.0.1'
