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

$sample = "# mode: comment stays`r`nupstream: SERVER_HOST:24800`r`nmode: adaptive`r`nmin_polling_rate: 250`r`n  max_polling_rate : 2000`r`npolling_rate: 1000`r`nclipboard: true`r`n"
$want = "# mode: comment stays`nupstream: SERVER_HOST:24800`nmode: fixed`npolling_rate: 1000`nclipboard: false`n"
Check 'sample: mode set to fixed, min/max dropped, clipboard off, LF endings' ((Convert-ToFixedConfig $sample) -ceq $want)

$example = [IO.File]::ReadAllText((Join-Path $repo 'contrib/config.example.yaml'))
$got = Convert-ToFixedConfig $example
$inLines = $example -split "`n"
$outLines = $got -split "`n"
Check 'example: one mode line and it is fixed' (@($outLines | Where-Object { $_ -match '^mode\s*:' }).Count -eq 1 -and ($outLines -contains 'mode: fixed'))
Check 'example: clipboard is false' ($outLines -contains 'clipboard: false')
Check 'example: no min/max keys left' (@($outLines | Where-Object { $_ -match '^\s*(min|max)_polling_rate\s*:' }).Count -eq 0)
Check 'example: comments and other keys unchanged' (
    (@($inLines | Where-Object { $_ -notmatch '^\s*(mode|min_polling_rate|max_polling_rate|clipboard)\s*:' }) -join "`n") -ceq
    (@($outLines | Where-Object { $_ -notmatch '^(mode|clipboard)\s*:' }) -join "`n"))

exit $failed
