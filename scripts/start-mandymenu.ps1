# Starts the game with MandyMenu on. Run it through Start-MandyMenu.cmd (double-click)
# after Setup-MandyMenu.cmd. Press F5 in game to open the menu.
# The console profile, DLSS, ray tracing and safe mode come from Options-MandyMenu.cmd
# (Documents\MandyMenu\launch.txt). For this start only:
#   -Safe   safe mode on
#   -More   other emulator settings, as for scripts\play.ps1: -More @{VICTORY_AMBIENT='1'}
param([switch]$Safe, [hashtable]$More = @{})
. (Join-Path $PSScriptRoot 'mandymenu-options.ps1')
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$gameFile = Join-Path $MandyData 'game.txt'
$release = Join-Path $root 'target\release'

function Stop-Start([string]$why) {
    Write-Host $why -ForegroundColor Red
    exit 1
}

if (-not (Test-Path (Join-Path $release 'victory.exe'))) { Stop-Start 'MandyMenu is not built yet: double-click Setup-MandyMenu.cmd first.' }
if (-not (Test-Path (Join-Path $release 'D3D12\D3D12Core.dll'))) { Stop-Start 'The D3D12 folder is missing: double-click Setup-MandyMenu.cmd first.' }
if (-not (Test-Path $gameFile)) { Stop-Start 'MandyMenu does not know where your game is: double-click Setup-MandyMenu.cmd first.' }
$game = (Get-Content -LiteralPath $gameFile -TotalCount 1).Trim()
if (-not (Test-Path -LiteralPath $game)) { Stop-Start "No $game any more: double-click Setup-MandyMenu.cmd and pick the game again." }
if (Get-Process victory -ErrorAction SilentlyContinue) { Stop-Start 'The game is already running.' }

$options = Read-MandyOptions
if ($Safe) { $options.safe = 'on' }
# DLSS needs NVIDIA's Streamline runtime (docs\dlss.md); without it the game's own upscaler is used.
$streamline = $options.streamline
$hasStreamline = Test-Path (Join-Path $streamline 'sl.interposer.dll')
$dlss = $options.dlss
if ($dlss -eq 'auto') { $dlss = if ($hasStreamline) { 'quality' } else { 'off' } }
elseif ($dlss -ne 'off' -and -not $hasStreamline) {
    Write-Host "DLSS is set to $dlss, but there is no sl.interposer.dll in $streamline; starting without it." -ForegroundColor Yellow
    $dlss = 'off'
}

$settings = @{ VICTORY_SPAWN = '1'; VICTORY_SPAWN_DATA = $MandyData }
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }
Write-Host "Starting $game with MandyMenu: $($options.console), DLSS $dlss, ray tracing $($options.raytracing), safe mode $($options.safe)."
Write-Host 'Change these with Options-MandyMenu.cmd. Press F5 in game to open the menu.'
& (Join-Path $PSScriptRoot 'play.ps1') -Exe $game -Build release -Console $options.console -Dlss $dlss -StreamlineDir $streamline `
    -RayTracing:($options.raytracing -eq 'on') -Safe:($options.safe -eq 'on') -More $settings
exit $LASTEXITCODE
