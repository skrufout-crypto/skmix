#requires -Version 5.1
<#
.SYNOPSIS
Pick a common reference, an SKMIX recording and a vMix recording.
.DESCRIPTION
With no file arguments, Windows prompts for three local files. The first
decoded frames must match. For different lead-ins, set the three zero-based
start offsets explicitly. Results go to Documents\SKMIX-Quality by default.
No live inputs, credentials, running mixers or network endpoints are needed.
.EXAMPLE
.\compare_with_vmix.ps1 -Reference ice.mp4 -Skmix skmix.flv -Vmix vmix.flv -SkmixStartFrame 4 -VmixStartFrame 12 -Frames 250
#>
[CmdletBinding()]
param(
    [Parameter(Position=0)][string] $Reference,
    [Parameter(Position=1)][string] $Skmix,
    [Parameter(Position=2)][string] $Vmix,
    [int] $ReferenceStartFrame = 0,
    [int] $SkmixStartFrame = 0,
    [int] $VmixStartFrame = 0,
    [int] $Frames = 0,
    [int[]] $CropFrames,
    [string[]] $CropRegions,
    [string] $OutputDir,
    [string] $FfmpegDir
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$interactive = -not ($Reference -and $Skmix -and $Vmix)
$windowsDialog = $interactive -and $env:OS -eq 'Windows_NT'
if ($windowsDialog) { Add-Type -AssemblyName System.Windows.Forms }

function Select-QualityVideo([string] $Title) {
    if (-not $windowsDialog) { return Read-Host $Title }
    $dialog = [System.Windows.Forms.OpenFileDialog]::new()
    try {
        $dialog.Title = $Title
        $dialog.Filter = 'Video|*.mp4;*.mov;*.mkv;*.flv;*.ts;*.mxf;*.avi|All files|*.*'
        $dialog.RestoreDirectory = $true
        if ($dialog.ShowDialog() -eq 'OK') { return $dialog.FileName }
    } finally {
        $dialog.Dispose()
    }
}

if (-not $Reference) { $Reference = Select-QualityVideo '1/3 - Original source used for both recordings' }
if (-not $Reference) { return }
if (-not $Skmix) { $Skmix = Select-QualityVideo '2/3 - Matched SKMIX recording' }
if (-not $Skmix) { return }
if (-not $Vmix) { $Vmix = Select-QualityVideo '3/3 - Matched vMix recording' }
if (-not $Vmix) { return }
if (-not $OutputDir) {
    $folder = [Environment]::GetFolderPath('MyDocuments')
    if (-not $folder) { $folder = $HOME }
    $OutputDir = Join-Path (Join-Path $folder 'SKMIX-Quality') (Get-Date -Format 'yyyyMMdd-HHmmss-fff')
}
$options = @{
    Reference = $Reference; ReferenceStartFrame = $ReferenceStartFrame
    Candidate = $Skmix; CandidateStartFrame = $SkmixStartFrame; CandidateName = 'SKMIX'
    SecondCandidate = $Vmix; SecondCandidateStartFrame = $VmixStartFrame; SecondCandidateName = 'vMix'
    OutputDir = $OutputDir; Frames = $Frames; FfmpegDir = $FfmpegDir
}
if ($CropFrames) { $options.CropFrames = $CropFrames }
if ($CropRegions) { $options.CropRegions = $CropRegions }
try {
    $rows = & (Join-Path $PSScriptRoot 'compare_quality.ps1') @options
    $rows
    if ($windowsDialog) {
        $summary = ($rows | Format-Table -AutoSize | Out-String).Trim()
        $null = [System.Windows.Forms.MessageBox]::Show(($summary + [Environment]::NewLine + $OutputDir), 'SKMIX quality comparison')
    }
} catch {
    if ($windowsDialog) {
        $null = [System.Windows.Forms.MessageBox]::Show($_.Exception.Message, 'Comparison failed')
    }
    throw
}
