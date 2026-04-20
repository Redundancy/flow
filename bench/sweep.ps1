# Sweep one FLOW_* env var across values and print hyperfine timing for each.
#
# Example:
#   powershell -File bench/sweep.ps1 -Var FLOW_CHUNK_SIZE -Values @(64,256,1024,4096,16384) -Script bench\expanded\chained-medium.dsl

param(
    [Parameter(Mandatory=$true)][string]$Var,
    [Parameter(Mandatory=$true)][int[]]$Values,
    [Parameter(Mandatory=$true)][string]$Script
)

# Normalise backslashes — forward-slash paths confuse Windows cmd when
# hyperfine delegates to it for command execution.
$Script = $Script.Replace('/', '\')
$Exe    = '.\target\release\flow.exe'

foreach ($v in $Values) {
    Write-Host ""
    Write-Host "=== $Var=$v ===" -ForegroundColor Cyan
    Remove-Item Env:FLOW_CHUNK_SIZE     -ErrorAction SilentlyContinue
    Remove-Item Env:FLOW_CHANNEL_DEPTH  -ErrorAction SilentlyContinue
    Remove-Item Env:FLOW_FOLD_SHARDS    -ErrorAction SilentlyContinue
    Set-Item -Path "env:$Var" -Value $v
    hyperfine --warmup 2 --min-runs 5 "$Exe --script-file $Script"
}
