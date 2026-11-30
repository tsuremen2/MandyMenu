# Starts the game with MandyMenu on. Run it through Start-MandyMenu.cmd (double-click)
# after Setup-MandyMenu.cmd. Press F5 in game to open the menu.
#   -Safe   without the emulator's newer, faster ways (try this first when the game crashes)
#   -Console series-x or series-s: the console profile the game sees. Series S is lighter (lower resolution,
#            smaller textures) for PCs with less graphics memory. Remembered for the next starts.
#   -More   other settings, as for scripts\play.ps1: -More @{VICTORY_AMBIENT='1'}
param([switch]$Safe, [ValidateSet('series-x', 'series-s')][string]$Console, [hashtable]$More = @{})
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$data = Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'MandyMenu'
$gameFile = Join-Path $data 'game.txt'
$consoleFile = Join-Path $data 'console.txt'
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

# ($Console is checked against the two names, so a bad console.txt goes through $model first.)
$model = $Console
if ($model) {
    Set-Content -LiteralPath $consoleFile -Value $model -Encoding UTF8
} elseif (Test-Path $consoleFile) {
    $model = (Get-Content -LiteralPath $consoleFile -TotalCount 1).Trim()
}
if ($model -notin 'series-x', 'series-s') { $model = 'series-x' }

# DLSS only where NVIDIA's Streamline runtime has been put (docs\dlss.md); the game's own upscaler otherwise.
$streamline = 'C:\streamline-2.14.16'
$dlss = if (Test-Path (Join-Path $streamline 'sl.interposer.dll')) { 'quality' } else { 'off' }

$settings = @{ VICTORY_SPAWN = '1'; VICTORY_SPAWN_DATA = $data }
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }
Write-Host "Starting $game as an Xbox $model with MandyMenu. Press F5 in game to open the menu."
& (Join-Path $PSScriptRoot 'play.ps1') -Exe $game -Build release -Console $model -Dlss $dlss -StreamlineDir $streamline -Safe:$Safe -More $settings
exit $LASTEXITCODE
