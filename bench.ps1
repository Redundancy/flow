$start = Get-Date
$count = 0

Get-ChildItem -Path bench_data/text/medium -Filter *.log -Recurse | ForEach-Object {
    $count += (Select-String -Path $_.FullName -Pattern "ERROR" -SimpleMatch).Count
}

$end = Get-Date
$time = ($end - $start).TotalSeconds
Write-Host "PowerShell found $count ERROR logs in $time seconds"
