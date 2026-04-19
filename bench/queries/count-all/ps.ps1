param([Parameter(Mandatory=$true)][string]$Path)
(Get-ChildItem -Path $Path -Filter *.json -Recurse).Count
