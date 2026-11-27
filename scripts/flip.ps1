<#
.SYNOPSIS
Alternate switches off/on within one benchmark recording from a fresh data copy.
.EXAMPLE
.\scripts\flip.ps1 -TitleExe D:\Game\title.exe -DataTemplate D:\Bench\seed `
  -OutDir D:\Bench\flip-upload-01 -Switches UPLOAD_AHEAD
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$TitleExe,
    [Parameter(Mandatory)][string]$DataTemplate,
    [Parameter(Mandatory)][string]$OutDir,
    [Parameter(Mandatory)][string[]]$Switches,
    [ValidateRange(0.001, 86400)][double]$Seconds = 90,
    [ValidateRange(0.5, 86400)][double]$Window = 3,
    [ValidateRange(0, 86400)][double]$Settle = 0.5,
    [ValidateRange(0, 86400)][double]$Warmup = 30,
    [string]$SaveSlot = 'default',
    [hashtable]$Common = @{},
    [string]$Exe = (Join-Path $PSScriptRoot '..\target\release\victory.exe'),
    [string[]]$RunArguments = @('--console', 'series-x'),
    [ValidateRange(1, 172800)][int]$TimeoutSeconds = 1200
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$Exe = (Resolve-Path -LiteralPath $Exe).Path
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { throw "Executable must be a file: $Exe" }
$exeHash = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash
if ($Switches.Count -eq 0) { throw 'Supply at least one switch' }
$Switches = @($Switches | ForEach-Object {
    $switchName = $_.Trim().ToUpperInvariant()
    if ($switchName -notmatch '^[A-Z_][A-Z0-9_]*$') { throw "Invalid switch name: $_" }
    if (-not $switchName.StartsWith('VICTORY_')) { $switchName = 'VICTORY_' + $switchName }
    $switchName
} | Select-Object -Unique)
foreach ($duration in @($Seconds, $Window, $Settle, $Warmup)) {
    if ([double]::IsNaN($duration) -or [double]::IsInfinity($duration)) { throw 'Durations must be finite' }
}
if ($Settle -ge $Window) { throw 'Settle must be less than Window' }
$TitleExe = (Resolve-Path -LiteralPath $TitleExe).Path
$DataTemplate = (Resolve-Path -LiteralPath $DataTemplate).Path
$OutDir = [IO.Path]::GetFullPath($OutDir)
if ($SaveSlot -notmatch '^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,63}$') { throw 'Invalid SaveSlot' }
if (-not (Test-Path -LiteralPath $DataTemplate -PathType Container)) { throw 'DataTemplate must be a data directory snapshot' }
if (Test-Path -LiteralPath $OutDir) { throw 'OutDir must be new; existing results are never overwritten' }
foreach ($path in @($DataTemplate, $OutDir)) {
    if ($path -eq $repo -or $path.StartsWith($repo + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Keep data snapshots and benchmark output outside the repository'
    }
}
if ($OutDir.StartsWith($DataTemplate + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'OutDir cannot be inside DataTemplate'
}
if ($TimeoutSeconds -le ($Seconds + $Warmup)) { throw 'TimeoutSeconds must also allow for fastboot' }
$reserved = @('VICTORY_BENCH', 'VICTORY_FRAMES_FILE', 'VICTORY_FAST_BOOT', 'VICTORY_DATA_DIR', 'VICTORY_SAVE_SLOT', 'VICTORY_FLIP')
foreach ($set in @($Common)) {
    foreach ($key in $set.Keys) {
        if ($key -cnotmatch '^VICTORY_[A-Z0-9_]+$' -or $key -in $reserved) {
            throw "Unsupported or runner-owned environment key: $key"
        }
        if ($null -eq $set[$key]) { throw "Use an omitted key for an unset switch: $key" }
    }
}
# Reject links before recursively copying the seed. The seed is never run or written.
$seedEntries = @(Get-Item -LiteralPath $DataTemplate) + @(Get-ChildItem -LiteralPath $DataTemplate -Recurse -Force)
if ($seedEntries | Where-Object { $_.Attributes -band [IO.FileAttributes]::ReparsePoint }) {
    throw 'DataTemplate must contain ordinary files/directories, without reparse points'
}
$seedFiles = @($seedEntries | Where-Object { -not $_.PSIsContainer } | Sort-Object FullName)
if ($seedFiles.Count -eq 0) { throw 'DataTemplate is empty; provide a snapshot of the repeatable scene' }
$titleDirs = @(Get-ChildItem -LiteralPath $DataTemplate -Directory | Where-Object { $_.Name -match '^[0-9A-Fa-f]{8}$' })
# This base reads <data root>/<8-digit title id>/{saves,storage} directly.
# SaveSlot stays for runner compatibility; VICTORY_SAVE_SLOT is ignored by this base.
$hasSlot = $false
foreach ($titleDir in $titleDirs) {
    $slotPath = $titleDir.FullName
    if ((Test-Path -LiteralPath (Join-Path $slotPath 'saves')) -or
        (Test-Path -LiteralPath (Join-Path $slotPath 'storage'))) { $hasSlot = $true }
}
if (-not $hasSlot) { throw 'No title saves or storage in DataTemplate; pass the whole data root' }
$seedHashes = @($seedFiles | ForEach-Object {
    @{ path = $_.FullName.Substring($DataTemplate.Length + 1); sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash }
})
[IO.Directory]::CreateDirectory($OutDir) | Out-Null

function Write-NewJson([string]$Path, $Value) {
    $stream = [IO.File]::Open($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
    $writer = [IO.StreamWriter]::new($stream, [Text.UTF8Encoding]::new($false))
    try { $writer.WriteLine(($Value | ConvertTo-Json -Depth 10)) } finally { $writer.Dispose() }
}
function Quote-Argument([string]$Value) {
    # CommandLineToArgvW rules: double slashes before quotes and the closing quote.
    '"' + [regex]::Replace([regex]::Replace($Value, '(\\*)"', '$1$1\"'), '(\\+)$', '$1$1') + '"'
}
$revision = (& git -C $repo rev-parse HEAD | Out-String).Trim()
$dirty = @(& git -C $repo status --porcelain)
Write-NewJson (Join-Path $OutDir 'experiment.json') @{
    revision = $revision; dirty = $dirty; exe = $Exe; exe_sha256 = $exeHash
    title_exe = $TitleExe; template = $DataTemplate; template_files = $seedHashes
    seconds = $Seconds; warmup = $Warmup; window = $Window; settle = $Settle; switches = $Switches
    common = $Common; save_slot = $SaveSlot; run_arguments = $RunArguments
    started_utc = [DateTime]::UtcNow.ToString('o'); cache_policy = 'shared configured cache; warm before comparing'
}
$culture = [Globalization.CultureInfo]::InvariantCulture
$name = 'F-001'
$data = Join-Path $OutDir ('data\' + $name)
[IO.Directory]::CreateDirectory($data) | Out-Null
Get-ChildItem -LiteralPath $DataTemplate -Force | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination $data -Recurse
}
# Verify the copy against the initial snapshot, catching a seed modified mid-experiment.
if (@(Get-ChildItem -LiteralPath $data -Recurse -File -Force).Count -ne $seedFiles.Count) {
    throw 'Seed file list changed; no run launched'
}
foreach ($file in $seedHashes) {
    if ((Get-FileHash -LiteralPath (Join-Path $data $file.path)).Hash -ne $file.sha256) {
        throw "Seed changed or copy failed for $($file.path); no run launched"
    }
}
$csv = Join-Path $OutDir ($name + '.csv')
$envSet = @{
    VICTORY_FAST_BOOT = '1'; VICTORY_SAVE_SLOT = $SaveSlot; VICTORY_DATA_DIR = $data
    VICTORY_FRAMES_FILE = $csv
    VICTORY_BENCH = $Seconds.ToString($culture) + ':' + $Warmup.ToString($culture)
    VICTORY_FLIP = ($Switches -join ',') + ':' + $Window.ToString($culture) + ':' + $Settle.ToString($culture)
}
foreach ($key in $Common.Keys) { $envSet[$key] = [string]$Common[$key] }
$info = [Diagnostics.ProcessStartInfo]::new()
$selectedExe = @{ path = $Exe; sha256 = $exeHash }
if ((Get-FileHash -LiteralPath $selectedExe.path -Algorithm SHA256).Hash -ne $selectedExe.sha256) {
    throw "Executable changed during the experiment; no run launched"
}
$info.FileName = $selectedExe.path
$info.WorkingDirectory = $repo
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$info.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden
$info.RedirectStandardOutput = $true
$info.RedirectStandardError = $true
$info.Arguments = (@('run', $TitleExe, '--execute') + $RunArguments | ForEach-Object { Quote-Argument $_ }) -join ' '
# Isolate this run from the shell, including SCARLETT aliases.
foreach ($key in @($info.EnvironmentVariables.Keys)) {
    if ($key -match '^(VICTORY|SCARLETT)_') { $info.EnvironmentVariables.Remove($key) }
}
foreach ($key in $envSet.Keys) { $info.EnvironmentVariables[$key] = $envSet[$key] }
Write-NewJson (Join-Path $OutDir ($name + '.json')) @{
    variant = 'F'; environment = $envSet
    arguments = $info.Arguments; started_utc = [DateTime]::UtcNow.ToString('o')
    exe = $selectedExe.path; exe_sha256 = $selectedExe.sha256
}
Write-Host "$name`: warmup $Warmup s, record $Seconds s"
$process = [Diagnostics.Process]::new()
$process.StartInfo = $info
$stdout = [IO.File]::Open((Join-Path $OutDir ($name + '.stdout.log')), [IO.FileMode]::CreateNew)
$stderr = [IO.File]::Open((Join-Path $OutDir ($name + '.stderr.log')), [IO.FileMode]::CreateNew)
$timedOut = $false
try {
    if (-not $process.Start()) { throw "Could not start $name" }
    # Background builds share the machine: the measured game runs above them.
    try { $process.PriorityClass = [Diagnostics.ProcessPriorityClass]::High } catch { Write-Warning "priority not raised: $_" }
    $outTask = $process.StandardOutput.BaseStream.CopyToAsync($stdout)
    $errTask = $process.StandardError.BaseStream.CopyToAsync($stderr)
    if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
        $timedOut = $true
        $process.Refresh()
        $null = $process.CloseMainWindow()
        if (-not $process.WaitForExit(30000)) {
            throw "Timed out: PID $($process.Id) did not close. No further runs started; close its window manually."
        }
    }
    $outTask.GetAwaiter().GetResult()
    $errTask.GetAwaiter().GetResult()
    $exitCode = $process.ExitCode
} finally {
    $stdout.Dispose(); $stderr.Dispose(); $process.Dispose()
}
$stdoutLines = @(Get-Content -LiteralPath (Join-Path $OutDir ($name + '.stdout.log')))
$stderrLines = @(Get-Content -LiteralPath (Join-Path $OutDir ($name + '.stderr.log')))
$logs = ($stdoutLines + $stderrLines) -join "`n"
$rejected = @($stdoutLines + $stderrLines | Where-Object { $_ -match 'flip: .* rejected:' } | Select-Object -Unique)
foreach ($line in $rejected) { Write-Warning "FLIP REJECTED: $line" }
$complete = -not $timedOut -and $exitCode -eq 0 -and
    $logs -match 'bench complete: frames=[1-9][0-9]*' -and (Test-Path -LiteralPath $csv) -and $rejected.Count -eq 0
Write-NewJson (Join-Path $OutDir ($name + '.complete.json')) @{
    complete = $complete; exit_code = $exitCode; timed_out = $timedOut
    flip_rejected = $rejected; ended_utc = [DateTime]::UtcNow.ToString('o')
}
$stdoutLines | Where-Object { $_ -match '^flip ' } | ForEach-Object { Write-Host $_ }
if (-not $complete) {
    throw "$name did not complete a flip benchmark (exit $exitCode, timeout $timedOut, rejected $($rejected.Count)); inspect its logs"
}
& python -B (Join-Path $repo 'scripts\bench-summary.py') --flip $csv
if ($LASTEXITCODE -ne 0) { throw "Flip summary failed with exit code $LASTEXITCODE" }
