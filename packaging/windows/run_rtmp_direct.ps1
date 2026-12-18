# Run only SKMIX with an explicit source IPv4 for a specific RTMP host.
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$IngestHost,
    [Parameter(Mandatory=$true)][string]$InterfaceAlias,
    [Parameter(Mandatory=$true)][string]$Config,
    [string]$Binary = (Join-Path $PSScriptRoot 'skmix.exe')
)
$ErrorActionPreference = 'Stop'
if ([Uri]::CheckHostName($IngestHost) -notin @('Dns','IPv4') -or $IngestHost -match '[/@?#:\s]') {
    throw 'Specify only the destination host, without a scheme, port or key.'
}
$interfaces = @(Get-NetIPAddress -AddressFamily IPv4 -AddressState Preferred |
    Where-Object { $_.InterfaceAlias -eq $InterfaceAlias -and -not $_.SkipAsSource -and $_.IPAddress -notlike '169.254.*' })
if ($interfaces.Count -ne 1) { throw 'Expected one active source IPv4 on the selected interface.' }
$profile = Get-Item -LiteralPath $Config
$app = Get-Item -LiteralPath $Binary
$previousHost = $env:SKMIX_RTMP_BIND_HOST
$previousIP = $env:SKMIX_RTMP_BIND_IP
try {
    $env:SKMIX_RTMP_BIND_HOST = $IngestHost
    $env:SKMIX_RTMP_BIND_IP = $interfaces[0].IPAddress
    & $app.FullName --config $profile.FullName
    if ($LASTEXITCODE) {throw "SKMIX exited with status $LASTEXITCODE."}
}
finally {
    $env:SKMIX_RTMP_BIND_HOST = $previousHost
    $env:SKMIX_RTMP_BIND_IP = $previousIP
}
