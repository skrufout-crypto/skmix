#requires -Version 5.1
# Run with "powershell -NoProfile -ExecutionPolicy RemoteSigned -File .\run_field_test.ps1 quick".
[CmdletBinding()]
param(
    [Parameter(Position=0)]
    [ValidateSet('quick','weak','soak8h','hardware')]
    [string] $ProfileName = 'quick',
    [Parameter(Position=1)]
    [string] $ResultsRoot = (Join-Path $env:LOCALAPPDATA 'SKMIX\FieldTests')
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$ProfileName = $ProfileName.ToLowerInvariant()
$profiles = @{
    quick = '01_quick_smoke'
    weak = '02_weak_pc_profile'
    soak8h = '03_soak_8h'
    hardware = '04_hardware_sdi_uvc'
}
$strictUtf8 = New-Object System.Text.UTF8Encoding($false, $true)
$blocked = '(?i)[a-z][a-z0-9+.-]*(?::|%3a)(?:/|\\/|%2f){2}|stream[_-]?key|passphrase|password|authorization|access[_-]?token|bearer\s|private key|github_pat_|gh[pousr]_[a-z0-9]{15,}'
$unsafeText = [Regex]::new($blocked, [Text.RegularExpressions.RegexOptions]::CultureInvariant)
function Test-ShareableLog {
    param([string] $Path)
    foreach ($line in [IO.File]::ReadLines($Path, $strictUtf8)) {
        $text = $line
        if ($Path.EndsWith('.svg')) { $text = $text.Replace('xmlns="http://www.w3.org/2000/svg"', '') }
        if ($text.Contains([char]0) -or $unsafeText.IsMatch($text)) { return $false }
    }
    return $true
}
function Assert-PlainFile {
    param([string] $Path)
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'A regular file is required. Links are not collected.'
    }
}
# Use framework classes directly. Some Windows PowerShell installations
# lack Get-FileHash and Compress-Archive even though .NET is present.
function Get-ReportDigest([IO.Stream] $Stream) {
    $hasher = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($hasher.ComputeHash($Stream)).Replace('-', '').ToLowerInvariant() }
    finally { $hasher.Dispose() }
}
function Get-ReportFileDigest([string] $File) {
    $inputFile = [IO.File]::OpenRead($File)
    try { return Get-ReportDigest $inputFile }
    finally { $inputFile.Dispose() }
}
function Save-CheckedResults {
    param([string] $OutputDir)
    $manifest = Join-Path $OutputDir 'SHA256SUMS.txt'
    Assert-PlainFile $manifest
    $digests = @{'SHA256SUMS.txt' = (Get-ReportFileDigest $manifest)}
    $files = @($manifest)
    foreach ($line in [IO.File]::ReadAllLines($manifest, $strictUtf8)) {
        if ($line -cnotmatch '^([0-9a-f]{64})  ([a-zA-Z0-9][a-zA-Z0-9_.-]{0,100}\.(?:csv|txt|svg|log|jsonl))$') {
            throw 'Invalid checksum record or disallowed file type.'
        }
        $digest = $Matches[1]
        $name = $Matches[2]
        if ($digests.ContainsKey($name) -or $name.Contains('..')) { throw 'Duplicate or invalid report name.' }
        $path = Join-Path $OutputDir $name
        Assert-PlainFile $path
        if ((Get-ReportFileDigest $path) -ne $digest) { throw 'Result checksum mismatch.' }
        if (-not (Test-ShareableLog $path)) { throw 'Unsafe text or URL in results. Nothing archived.' }
        $files += $path
        $digests[$name] = $digest
    }
    if ($files.Count -lt 2) { throw 'No reports to collect.' }
    $zip = "$OutputDir.zip"
    $pending = "$OutputDir.pending.zip"
    if ([IO.File]::Exists($zip) -or [IO.File]::Exists($pending)) { throw 'Archive path collision.' }
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $writer = [IO.Compression.ZipFile]::Open($pending, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in $files) {
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($writer, $file, [IO.Path]::GetFileName($file))
        }
    } finally { $writer.Dispose() }
    $reader = [IO.Compression.ZipFile]::OpenRead($pending)
    try {
        foreach ($entry in $reader.Entries) {
            $name = $entry.FullName
            if (-not $digests.ContainsKey($name)) { throw 'Unexpected archive entry.' }
            $stream = $entry.Open()
            try { $actual = (Get-ReportDigest $stream) }
            finally { $stream.Dispose() }
            if ($actual -ne $digests[$name]) { throw 'Checksum mismatch inside the ZIP.' }
            $digests.Remove($name)
        }
        if ($digests.Count -ne 0) { throw 'Incomplete result archive.' }
    } finally { $reader.Dispose() }
    [IO.File]::Move($pending, $zip)
    Write-Output "Validated archive: $zip"
    Write-Output "SHA-256: $((Get-ReportFileDigest $zip))"
}
$previousPath = $env:PATH
$base = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ResultsRoot)
Push-Location -LiteralPath $PSScriptRoot
try {
    foreach ($name in 'skmix.exe','ffprobe.exe','ffmpeg.exe','media\slate.png','media\loop.mp4',
             "profiles\$($profiles[$ProfileName]).toml") {
        Assert-PlainFile (Join-Path $PSScriptRoot $name)
    }
    $env:PATH = "$PSScriptRoot;$previousPath"
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    $suffix = [Guid]::NewGuid().ToString('N').Substring(0,8)
    $dir = Join-Path $base "SKMIX-$ProfileName-$stamp-$suffix"
    [void][IO.Directory]::CreateDirectory($base)
    if (Test-Path -LiteralPath $dir) { throw 'Result directory already exists.' }
    [void][IO.Directory]::CreateDirectory($dir)
    Write-Output "Local results: $dir"
    & "$PSScriptRoot\skmix.exe" --field-test $ProfileName --field-dir $dir
    $status = $LASTEXITCODE
    Write-Output "SKMIX exit code: $status"
    if (Test-Path -LiteralPath (Join-Path $dir 'SHA256SUMS.txt')) {
        Save-CheckedResults $dir
    } elseif ($status -eq 0) { throw 'No checksum manifest from SKMIX.' }
    else { Write-Warning 'No manifest. Results remain local.' }
} finally {
    $env:PATH = $previousPath
    Pop-Location
}
exit $status
