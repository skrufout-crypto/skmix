#requires -Version 5.1
<#
.SYNOPSIS
Compare one or two local recordings against the same source with FFmpeg.
.DESCRIPTION
Use the unencoded source or the highest-quality original as Reference.
All start offsets are zero-based decoded frame numbers in their own files.
Choose offsets that show the same action. This script checks CFR timestamps,
but cannot infer an editorial cut, a frozen image or an encoder's content delay.

Frames counts samples at the slowest candidate rate. By default compare up
to ten seconds of common footage. A 25p test uses reference frames 0,2,4,...
from a 50p source, a 50p test uses every source frame over the same duration.
Metrics use 8-bit 4:2:0. Each PNG shows reference left and candidate right
at 400 percent with nearest-neighbour scaling. Default crop regions target
motion, scoreboard text and the gradient panel of the SK ice test chart.
CropFrames selects three indices on the slowest candidate grid.
CropRegions accepts three even-pixel rectangles as width:height:x:y.

Requires ffmpeg with libvmaf and ffprobe beside this script, in FfmpegDir,
or on PATH. The output folder must be new or empty.
.EXAMPLE
.\compare_quality.ps1 -Reference ice.mp4 -Candidate program.flv -ReferenceStartFrame 12 -CandidateStartFrame 2 -Frames 250
.EXAMPLE
.\compare_quality.ps1 -Reference ice.mp4 -Candidate blend.mp4 -SecondCandidate full.mp4 -CropFrames 10,40,60 -OutputDir test01
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory, Position=0)][string] $Reference,
    [Parameter(Mandatory, Position=1)][string] $Candidate,
    [Alias('Candidate2')][string] $SecondCandidate,
    [ValidateRange(0, 10000000)][int] $ReferenceStartFrame = 0,
    [ValidateRange(0, 10000000)][int] $CandidateStartFrame = 0,
    [Alias('Candidate2StartFrame')][ValidateRange(0, 10000000)][int] $SecondCandidateStartFrame = 0,
    [ValidateRange(0, 1000000)][int] $Frames = 0,
    [ValidateCount(3, 3)][int[]] $CropFrames,
    [ValidateCount(3, 3)][string[]] $CropRegions,
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9_-]*$')][string] $CandidateName = 'A',
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9_-]*$')][string] $SecondCandidateName = 'B',
    [string] $OutputDir = (Join-Path $PWD ('quality-' + (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))),
    [string] $FfmpegDir
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

function Find-QualityTool([string] $Name) {
    if ($FfmpegDir) {
        return (Get-Command -Name (Join-Path $FfmpegDir $Name) -CommandType Application).Source
    }
    foreach ($folder in @($PSScriptRoot, (Split-Path -Parent $PSScriptRoot))) {
        $tool = Get-Command -Name (Join-Path $folder $Name) -CommandType Application -ErrorAction SilentlyContinue
        if ($tool) { return $tool.Source }
    }
    return (Get-Command -Name $Name -CommandType Application).Source
}

function Read-QualityClip([string] $File, [string] $Label, [int] $Start) {
    if (-not (Test-Path -LiteralPath $File -PathType Leaf)) {
        throw "Expected a local video file for $Label."
    }
    $path = (Get-Item -LiteralPath $File).FullName
    # Include a short reorder margin for codecs with B-frames.
    $limit = $Start + 16 + $(if ($Frames) { 2 * $Frames } else { 600 })
    $details = & $ffprobe -v error -threads 2 -protocol_whitelist file -select_streams v:0 -read_intervals "%+#$limit" -show_entries stream=width,height,avg_frame_rate,r_frame_rate:frame=best_effort_timestamp_time -of json -i $path
    if ($LASTEXITCODE -ne 0) { throw "ffprobe failed for $Label." }
    $info = ($details -join [Environment]::NewLine) | ConvertFrom-Json
    if ($info.streams.Count -ne 1 -or $info.frames.Count -le $Start) {
        throw "Missing video or start frame in $Label."
    }
    $video = $info.streams[0]
    $fps = 0
    foreach ($rational in @($video.avg_frame_rate, $video.r_frame_rate)) {
        $n, $d = $rational.Split('/')
        if ([double]$d -gt 0 -and ([double]$n / [double]$d) -in @(25, 30, 50, 60)) {
            $fps = [int]([double]$n / [double]$d)
            break
        }
    }
    if (-not $fps) { throw "Expected 25, 30, 50 or 60 fps for $Label." }
    return [PSCustomObject]@{
        Label = $Label; Path = $path; Start = $Start; Rate = $fps
        Width = $video.width; Height = $video.height
        Pictures = $info.frames; Available = $info.frames.Count - $Start
    }
}

function Assert-QualityCadence($Clip, [int] $Count) {
    if ($Count -gt $Clip.Available) { throw "Too few frames in $($Clip.Label) for this window." }
    $initial = [double]$Clip.Pictures[$Clip.Start].best_effort_timestamp_time
    for ($i = 0; $i -lt $Count; $i++) {
        $index = $Clip.Start + $i
        $time = [double]$Clip.Pictures[$index].best_effort_timestamp_time
        # Millisecond clocks in FLV/MKV round the 30p and 60p timestamps.
        if ([Math]::Abs($time - $initial - $i / $Clip.Rate) -gt 0.002) {
            throw "CFR discontinuity at frame $index of $($Clip.Label). Choose a continuous window."
        }
    }
}

function Get-QualityBranch([int] $InputNumber, $Clip, [int] $Step, [int] $Count, [int] $Rate, [string] $Prefix) {
    $end = $Clip.Start + ($Count - 1) * $Step + 1
    $chain = "[$($InputNumber):v:0]trim=start_frame=$($Clip.Start):end_frame=$end,"
    if ($Step -eq 2) { $chain += 'select=not(mod(n\,2)),' }
    return $chain + "settb=1/$Rate,setpts=N,format=yuv420p,split=6[$($Prefix)v][$($Prefix)s][$($Prefix)p][$($Prefix)0][$($Prefix)1][$($Prefix)2]"
}

function Invoke-QualityComparison($Test) {
    $step = [int]($source.Rate / $Test.Rate)
    $multiple = [int]($Test.Rate / $slowest)
    $count = $samples * $multiple
    $name = $Test.Label
    $graph = @(
        (Get-QualityBranch 0 $source $step $count $Test.Rate 'r')
        (Get-QualityBranch 1 $Test 1 $count $Test.Rate 't')
        "[tv][rv]libvmaf=shortest=1:repeatlast=0:n_threads=2:log_fmt=csv:log_path=$name-vmaf.csv[v]"
        "[ts][rs]ssim=shortest=1:repeatlast=0:stats_file=$name-ssim.log[s]"
        "[tp][rp]psnr=shortest=1:repeatlast=0:stats_file=$name-psnr.log[p]"
    )
    $outputs = @('-map', '[v]', '-map', '[s]', '-map', '[p]', '-f', 'null', '-')
    $images = @()
    for ($i = 0; $i -lt 3; $i++) {
        $relative = $CropFrames[$i] * $multiple
        $refIndex = $source.Start + $relative * $step
        $testIndex = $Test.Start + $relative
        $file = "$name-$($i + 1)-ref$refIndex-test$testIndex-400pct.png"
        $images += $file
        foreach ($side in @('r', 't')) {
            $graph += "[$side$i]select=eq(n\,$relative),setpts=PTS-STARTPTS,crop=$($CropRegions[$i])[$($side)crop$i]"
        }
        $graph += "[rcrop$i][tcrop$i]hstack=inputs=2:shortest=1,scale=iw*4:ih*4:flags=neighbor:in_color_matrix=bt709,format=rgb24[c$i]"
        $outputs += @('-map', "[c$i]", '-c:v', 'png', '-threads', '1', '-frames:v', '1', '-update', '1', $file)
    }
    $options = @('-nostdin', '-hide_banner', '-nostats', '-n', '-xerror', '-filter_complex_threads', '2')
    foreach ($clip in @($source, $Test)) {
        $options += @('-protocol_whitelist', 'file', '-threads', '2', '-noautorotate', '-i', $clip.Path)
    }
    $options += @('-filter_complex', ($graph -join ';')) + $outputs
    # Windows PowerShell wraps native stderr in ErrorRecord even on success.
    $ErrorActionPreference = 'Continue'
    $lines = & $ffmpeg @options 2>&1
    $status = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($status -ne 0) {
        throw "FFmpeg failed for $name, exit $status. Check libvmaf availability and video decoding."
    }
    $log = $lines -join [Environment]::NewLine
    $vmaf = [regex]::Match($log, 'VMAF score:\s*([\d.]+)').Groups[1].Value
    $ssim = [regex]::Match($log, 'SSIM .*?All:([-\d.]+)').Groups[1].Value
    $psnr = [regex]::Match($log, 'PSNR .*?average:([\d.]+|inf)').Groups[1].Value
    if (-not ($vmaf -and $ssim -and $psnr)) { throw "Incomplete metrics for $name." }
    if ((Get-Content -LiteralPath "$name-vmaf.csv" | Measure-Object).Count -ne ($count + 1) -or
        (Get-Content -LiteralPath "$name-ssim.log" | Measure-Object).Count -ne $count -or
        (Get-Content -LiteralPath "$name-psnr.log" | Measure-Object).Count -ne $count) {
        throw "Expected exactly $count comparisons per metric for $name."
    }
    foreach ($file in $images) {
        if ((Get-Item -LiteralPath $file).Length -eq 0) { throw "Empty PNG for $name." }
    }
    [PSCustomObject]@{
        Candidate = $name; ReferenceFPS = $source.Rate; CandidateFPS = $Test.Rate
        ReferenceStartFrame = $source.Start; CandidateStartFrame = $Test.Start
        ReferenceStep = $step; Frames = $count; VMAF = $vmaf; SSIM = $ssim; PSNR_dB = $psnr
        CropRegions = ($CropRegions -join '|'); Crops_400pct = ($images -join '|')
    }
}

$ffmpeg = Find-QualityTool 'ffmpeg'
$ffprobe = Find-QualityTool 'ffprobe'
$source = Read-QualityClip $Reference 'reference' $ReferenceStartFrame
$tests = @(Read-QualityClip $Candidate $CandidateName $CandidateStartFrame)
if ($SecondCandidate) {
    if ($CandidateName -eq $SecondCandidateName) { throw 'Candidate labels must differ.' }
    $tests += Read-QualityClip $SecondCandidate $SecondCandidateName $SecondCandidateStartFrame
}
$slowest = ($tests | Measure-Object -Property Rate -Minimum).Minimum
foreach ($test in $tests) {
    if ($test.Width -ne $source.Width -or $test.Height -ne $source.Height) {
        throw 'Use the same resolution for all inputs. Metric comparisons never resize a video.'
    }
    if ($source.Rate / $test.Rate -notin @(1, 2)) {
        throw 'Candidate rate must equal the reference rate or half of it.'
    }
}
$samples = $Frames
if (-not $samples) {
    $samples = 10 * $slowest
    foreach ($clip in @($source) + $tests) {
        $samples = [Math]::Min([double]$samples, [Math]::Floor($clip.Available * $slowest / $clip.Rate))
    }
}
if ($samples -lt 3) { throw 'Select at least three aligned samples.' }
$refCount = 0
foreach ($test in $tests) {
    $count = $samples * $test.Rate / $slowest
    Assert-QualityCadence $test $count
    $refCount = [Math]::Max([double]$refCount, ($count - 1) * ($source.Rate / $test.Rate) + 1)
}
Assert-QualityCadence $source $refCount
if (-not $CropFrames) {
    $CropFrames = @(1, 3, 5) | ForEach-Object { [int][Math]::Floor($samples * $_ / 6) }
}
if (@($CropFrames | Sort-Object -Unique).Count -ne 3 -or
    ($CropFrames | Measure-Object -Minimum).Minimum -lt 0 -or
    ($CropFrames | Measure-Object -Maximum).Maximum -ge $samples) {
    throw "Choose three distinct crop indices in the range 0 to $($samples - 1)."
}
if (-not $CropRegions) {
    $CropRegions = foreach ($region in @('320:180:800:450', '320:180:310:24', '320:180:1510:8')) {
        $rect = [int[]]$region.Split(':')
        for ($i = 0; $i -lt 4; $i++) {
            $ratio = if ($i % 2 -eq 0) { $source.Width / 1920 } else { $source.Height / 1080 }
            $rect[$i] = 2 * [Math]::Floor($rect[$i] * $ratio / 2)
        }
        $rect -join ':'
    }
}
foreach ($region in $CropRegions) {
    if ($region -notmatch '^\d+:\d+:\d+:\d+$') { throw 'Expected width:height:x:y for each crop.' }
    $w, $h, $x, $y = [int[]]$region.Split(':')
    if ($w -lt 2 -or $h -lt 2 -or $x + $w -gt $source.Width -or $y + $h -gt $source.Height -or
        ($w -bor $h -bor $x -bor $y) % 2 -ne 0) {
        throw 'Select even CropRegions that fit inside the source picture.'
    }
}
if (Test-Path -LiteralPath $OutputDir) {
    if (-not (Test-Path -LiteralPath $OutputDir -PathType Container) -or
        @(Get-ChildItem -LiteralPath $OutputDir -Force).Count -gt 0) {
        throw 'Use a new or empty OutputDir.'
    }
} else {
    $null = New-Item -Path $OutputDir -ItemType Directory
}
Push-Location -LiteralPath $OutputDir
try {
    $rows = foreach ($test in $tests) { Invoke-QualityComparison $test }
    $rows | Export-Csv -LiteralPath 'metrics.csv' -NoTypeInformation -Encoding UTF8
    Write-Host "Results in $PWD. Each crop shows the source on the left."
    $rows | Select-Object Candidate, CandidateFPS, Frames, VMAF, SSIM, PSNR_dB
} finally {
    Pop-Location
}
