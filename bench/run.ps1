# Orchestrator for flow vs python vs powershell benchmarks via hyperfine.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File bench\run.ps1            # all scenarios
#   powershell -ExecutionPolicy Bypass -File bench\run.ps1 -Workload count-error
#
# Results land in bench\results\<workload>-<size>.md.
# Requires hyperfine on PATH and a release build of flow.

param(
    [string]$Workload = "",
    [int]$Warmup = 2,
    [int]$MinRuns = 5
)

$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")

if (-not (Get-Command hyperfine -ErrorAction SilentlyContinue)) {
    Write-Error "hyperfine not found on PATH"
    exit 1
}

$flow = ".\target\release\flow.exe"
if (-not (Test-Path $flow)) {
    Write-Host "Building $flow ..."
    cargo build --release --quiet
}

New-Item -ItemType Directory -Force -Path "bench\results", "bench\expanded" | Out-Null

function Run-Scenario {
    param(
        [string]$WorkloadName,
        [string]$Corpus,     # e.g. text/small
        [string]$SizeLabel   # small, medium, large
    )

    if ($Workload -and $WorkloadName -ne $Workload) { return }

    $dataPath = "bench_data/$Corpus"
    if (-not (Test-Path $dataPath)) {
        Write-Host "  ! skipping $WorkloadName/$Corpus : $dataPath missing (run datagen)" -ForegroundColor Yellow
        return
    }

    $dslTemplate = "bench\queries\$WorkloadName\flow.dsl"
    $pyScript    = "bench\queries\$WorkloadName\py.py"
    $psScript    = "bench\queries\$WorkloadName\ps.ps1"

    # Expand the @PATH@ placeholder into a concrete .dsl file so the command
    # line stays short and quoting stays sane.
    $expandedDsl = "bench\expanded\$WorkloadName-$($Corpus -replace '/','-').dsl"
    (Get-Content $dslTemplate -Raw) -replace '@PATH@', $dataPath | Set-Content -Path $expandedDsl -NoNewline

    $resultsFile = "bench\results\$WorkloadName-$SizeLabel.md"

    Write-Host ""
    Write-Host "=== $WorkloadName on $Corpus ===" -ForegroundColor Cyan

    # Hyperfine suppresses command stdout by default (--output null). Running
    # without --shell avoids a cmd.exe bug where the wrapping shell silently
    # no-ops long commands on Windows.
    hyperfine `
        --warmup $Warmup --min-runs $MinRuns `
        --command-name "flow"       "$flow --script-file $expandedDsl" `
        --command-name "python"     "python $pyScript $dataPath" `
        --command-name "powershell" "powershell -NoProfile -ExecutionPolicy Bypass -File $psScript -Path $dataPath" `
        --export-markdown $resultsFile
}

# --- Scenarios ---------------------------------------------------------
# count-error: cheap substring filter over text logs (VRL filter path).
Run-Scenario count-error    text/small         small
Run-Scenario count-error    text/medium        medium
Run-Scenario count-error    text/large         large

# search-error: same query via the SIMD search stage (memmem) — compare
# directly against count-error to see the VRL-filter overhead.
Run-Scenario search-error   text/small         small
Run-Scenario search-error   text/medium        medium
Run-Scenario search-error   text/large         large

# count-all: pure discovery/open/read over many tiny JSON files.
Run-Scenario count-all      json-small/small   small
Run-Scenario count-all      json-small/medium  medium
Run-Scenario count-all      json-small/large   large

# group-by-level: JSON parse + fold — stresses VRL transform.
Run-Scenario group-by-level jsonl/small        small
Run-Scenario group-by-level jsonl/medium       medium

# chained: search + since + fold — exercises stage fusion (3 pure stages
# collapse to one worker pool) and gives the runtime room to beat a
# naive serial loop in the baseline scripts.
Run-Scenario chained        text/small         small
Run-Scenario chained        text/medium        medium
Run-Scenario chained        text/large         large

Write-Host ""
Write-Host "Done. Results in bench\results\*.md" -ForegroundColor Green
