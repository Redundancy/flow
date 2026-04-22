param([Parameter(Mandatory=$true)][string]$Path)
$since = [DateTimeOffset]::Parse("2024-01-20T10:00:00Z").ToUnixTimeSeconds()
$until = [DateTimeOffset]::Parse("2024-01-20T11:00:00Z").ToUnixTimeSeconds()
$c = 0
Get-ChildItem -Path $Path -Filter *.log -Recurse | ForEach-Object {
    foreach ($line in [System.IO.File]::ReadLines($_.FullName)) {
        $sp = $line.IndexOf(' ')
        if ($sp -le 0) { continue }
        $tsStr = $line.Substring(0, $sp)
        $ts = 0L
        if ([long]::TryParse($tsStr, [ref]$ts)) {
            if ($ts -ge $since -and $ts -le $until) { $c++ }
        }
    }
}
$c
