# Checks how install.ps1 turns contrib/config.example.yaml into a Windows
# config, and that -Uninstall goes on past what it cannot remove. Runs on
# any PowerShell, including pwsh on Linux:
#   pwsh -NoProfile -File scripts/test-install-ps1.ps1
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
. (Join-Path $repo 'install.ps1')

$failed = 0
function Check([string]$Desc, [bool]$Ok) {
    if ($Ok) {
        Write-Host "ok   $Desc"
    } else {
        Write-Host "FAIL $Desc"
        $script:failed = 1
    }
}

$sample = "# clipboard: comment stays`r`nupstream: SERVER_HOST:24800`r`nmode: adaptive`r`n  clipboard : true`r`npolling_rate: 1000`r`n"
$want = "# clipboard: comment stays`nupstream: SERVER_HOST:24800`nmode: adaptive`nclipboard: false`npolling_rate: 1000`n"
Check 'sample: clipboard set to false, the rest kept, LF endings' ((Convert-ToWindowsConfig $sample) -ceq $want)

$example = [IO.File]::ReadAllText((Join-Path $repo 'contrib/config.example.yaml'))
$got = Convert-ToWindowsConfig $example
$inLines = $example -split "`n"
$outLines = $got -split "`n"
Check 'example: one clipboard line and it is false' (@($outLines | Where-Object { $_ -match '^clipboard\s*:' }).Count -eq 1 -and ($outLines -contains 'clipboard: false'))
Check 'example: mode stays adaptive' ($outLines -contains 'mode: adaptive')
Check 'example: comments and other keys unchanged' (
    (@($inLines | Where-Object { $_ -notmatch '^\s*clipboard\s*:' }) -join "`n") -ceq
    (@($outLines | Where-Object { $_ -notmatch '^clipboard\s*:' }) -join "`n"))

# -Uninstall goes on past what it cannot remove and names it.
$dir = Join-Path ([IO.Path]::GetTempPath()) "synergy-middle-test-ps1-$PID"
$state = Join-Path $dir 'state'
$lock = Join-Path $state 'instance.lock'
New-Item -ItemType Directory -Force -Path $state | Out-Null
[IO.File]::WriteAllText($lock, '')
$script:Left = @()
$gone = Join-Path $dir 'gone.txt'
[IO.File]::WriteAllText($gone, '')
Check 'a file that can go is removed' ((Remove-Path $gone) -and -not (Test-Path -LiteralPath $gone) -and $script:Left.Count -eq 0)
$windows = ($null -eq $IsWindows) -or $IsWindows
$held = $null
if ($windows) {
    $held = [IO.File]::Open($lock, 'Open', 'ReadWrite', 'None')
} else {
    chmod 555 $state
}
$root = (-not $windows) -and ((id -u) -eq '0')
if ($root) {
    Write-Host 'skip a folder in use: root removes anything'
} else {
    $ok = Remove-Path $state ' (log)' -Recurse
    Check 'a folder in use is left, named, and the script goes on' ((-not $ok) -and ($script:Left -contains $state) -and (Test-Path -LiteralPath $lock))
}
if ($held) {
    $held.Dispose()
} else {
    chmod 755 $state
}
Remove-Item -LiteralPath $dir -Recurse -Force

# -Uninstall goes on past a process it cannot stop.
$start = @{
    FilePath = (Get-Process -Id $PID).Path
    ArgumentList = @('-NoProfile', '-Command', 'Start-Sleep 60')
    PassThru = $true
}
if ($windows) {
    $start.WindowStyle = 'Hidden'
}
$child = Start-Process @start
$got = @(Stop-Installed @($child.Id, [int]::MaxValue))
Check 'one it can stop is stopped, one it cannot is named and skipped' ($got.Count -eq 1 -and $got[0] -eq $child.Id -and $child.HasExited)

exit $failed
