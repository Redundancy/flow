param([Parameter(Mandatory=$true)][string]$Path)
$bound = 1604188800
$c = 0
Get-ChildItem -Path $Path -Filter *.log -Recurse | ForEach-Object {
    Get-Content -Path $_.FullName | ForEach-Object {
        if ($_ -match "ERROR") {
            $sp = $_.IndexOf(" ")
            if ($sp -gt 0) {
                $tsStr = $_.Substring(0, $sp)
                [int64]$ts = 0
                if ([int64]::TryParse($tsStr, [ref]$ts)) {
                    if ($ts -ge $bound) { $c++ }
                }
            }
        }
    }
}
$c
