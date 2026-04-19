param([Parameter(Mandatory=$true)][string]$Path)
$counts = @{}
Get-ChildItem -Path $Path -Filter *.jsonl -Recurse | ForEach-Object {
    Get-Content -Path $_.FullName | ForEach-Object {
        if ($_.Trim()) {
            $d = $_ | ConvertFrom-Json
            $lvl = $d.level
            if ($counts.ContainsKey($lvl)) { $counts[$lvl]++ } else { $counts[$lvl] = 1 }
        }
    }
}
$counts.GetEnumerator() | Sort-Object Key | ForEach-Object { "$($_.Key): $($_.Value)" }
