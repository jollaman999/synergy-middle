# Checks how install.ps1 turns contrib/config.example.yaml into a Windows
# config. Runs on any PowerShell, including pwsh on Linux:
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

exit $failed
