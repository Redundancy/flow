param([Parameter(Mandatory=$true)][string]$Path)
$c = 0
Get-ChildItem -Path $Path -Filter *.log -Recurse | ForEach-Object {
    $c += (Select-String -Path $_.FullName -Pattern "ERROR" -SimpleMatch).Count
}
$c
