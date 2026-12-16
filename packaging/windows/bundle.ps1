#requires -Version 7.0
# Builder only. Set FFMPEG_DIR and SRT_DIR to the pinned shared FFmpeg and MSVC SRT trees.
# Add -WixDir <path to WiX 3.14.1 binaries> to produce a per-machine MSI as well.
# Pass the same feature list that built the executable. Do not bundle "lab" binaries.
[CmdletBinding()]
param(
    [string] $Binary = "$PSScriptRoot\..\..\target\release\skmix.exe",
    [string] $Destination = "$PSScriptRoot\..\..\artifacts\packages",
    [string] $Features = "gui,gpl-codecs,capture,ndi,srt,decklink,aja-ntv2",
    [string] $CrtDir,
    [string] $AjaLicense,
    [string] $WixDir,
    [string] $Python = "python"
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) { throw 'Use x64 PowerShell on Windows' }
if (-not $CrtDir) {
    $locator = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $locator -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw 'Provide -CrtDir pointing to the licensed x64 VC Release Redist directory.' }
    $dirs = Get-ChildItem -Path "$vs\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT" -Directory |
        Sort-Object -Descending -Property { [version]$_.Parent.Parent.Name }
    $CrtDir = ($dirs | Select-Object -First 1).FullName
}
if (-not $CrtDir) { throw 'No x64 VC runtime found. Supply -CrtDir.' }
$parameters = @("$PSScriptRoot\..\bundle.py", '--binary', $Binary, '--destination', $Destination,
                '--features', $Features, '--crt', $CrtDir)
if ($WixDir) { $parameters += @('--wix', $WixDir) }
if ($AjaLicense) { $parameters += @('--aja-license', $AjaLicense) }
& $Python @parameters
if ($LASTEXITCODE -ne 0) { throw "Packaging failed with exit code $LASTEXITCODE" }
