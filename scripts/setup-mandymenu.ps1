# One-time setup for MandyMenu. Run it through Setup-MandyMenu.cmd (double-click).
# It checks the build tools, builds the menu, puts the Direct3D 12 Agility SDK
# beside it and remembers where your game is. Safe to run again, for example
# after downloading a newer MandyMenu.
#   -Game <path>   your game_scarlett_master.exe, without asking
#   -NoBuild       skip the build (only the other steps)
param([string]$Game, [switch]$NoBuild)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$data = Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'MandyMenu'
$gameFile = Join-Path $data 'game.txt'
$release = Join-Path $root 'target\release'
# The version victory.exe asks for (D3D12SDKVersion in apps\victory\src\main.rs).
$agility = '1.620.2'

function Stop-Setup([string]$why) {
    Write-Host ''
    Write-Host $why -ForegroundColor Red
    exit 1
}
function Write-Step([string]$text) {
    Write-Host ''
    Write-Host "== $text" -ForegroundColor Cyan
}
function Test-Game([string]$path) {
    $path -and (Test-Path -LiteralPath $path -PathType Leaf) -and
        ((Split-Path $path -Leaf) -ieq 'game_scarlett_master.exe')
}

Write-Step '1/4  Build tools'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Stop-Setup ("Rust is not installed.`n" +
        "Install it from https://rustup.rs (the default options are fine), then close this window and " +
        "double-click Setup-MandyMenu.cmd again.")
}
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vc = $null
if (Test-Path $vswhere) {
    $vc = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
}
if (-not $vc) {
    Stop-Setup ("The Microsoft C++ build tools are missing.`n" +
        "Install 'Build Tools for Visual Studio' from https://visualstudio.microsoft.com/downloads/ and tick " +
        "'Desktop development with C++', then double-click Setup-MandyMenu.cmd again.")
}
Write-Host 'Rust and the C++ build tools are installed.'

Write-Step '2/4  Your game'
New-Item -ItemType Directory -Force $data | Out-Null
$saved = if (Test-Path $gameFile) { (Get-Content -LiteralPath $gameFile -TotalCount 1).Trim() } else { $null }
if (-not $Game -and (Test-Game $saved)) {
    Write-Host "Game: $saved"
    $answer = Read-Host 'Press Enter to keep it, or type C to choose another'
    if ($answer -notmatch '^\s*c') { $Game = $saved }
}
if (-not $Game) {
    Write-Host 'Pick game_scarlett_master.exe in your own copy of the game.'
    try {
        Add-Type -AssemblyName System.Windows.Forms
        $dialog = New-Object System.Windows.Forms.OpenFileDialog
        $dialog.Title = 'Pick game_scarlett_master.exe'
        $dialog.Filter = 'GTA VI (game_scarlett_master.exe)|game_scarlett_master.exe|All programs (*.exe)|*.exe'
        if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { $Game = $dialog.FileName }
    } catch {
        $Game = (Read-Host 'Paste the full path of game_scarlett_master.exe').Trim('"', ' ')
    }
}
if (-not (Test-Game $Game)) {
    Stop-Setup "That is not game_scarlett_master.exe. Run Setup-MandyMenu.cmd again and pick the game's own exe."
}
$Game = (Resolve-Path -LiteralPath $Game).Path
if ($Game.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) {
    Stop-Setup "Keep the game outside the MandyMenu folder ($root); the emulator refuses game files inside it."
}
Set-Content -LiteralPath $gameFile -Value $Game -Encoding UTF8
Write-Host "Saved: $Game"

# The console profile the game sees (Start-MandyMenu.cmd -Console changes it too).
$consoleFile = Join-Path $data 'console.txt'
$console = if (Test-Path $consoleFile) { (Get-Content -LiteralPath $consoleFile -TotalCount 1).Trim() } else { 'series-x' }
if ($console -notin 'series-x', 'series-s') { $console = 'series-x' }
Write-Host ''
Write-Host "Console profile: $console"
Write-Host '  series-x  the full picture (the default)'
Write-Host '  series-s  lower resolution and smaller textures, for less graphics memory'
$answer = Read-Host 'Press Enter to keep it, or type X or S'
if ($answer -match '^\s*x') { $console = 'series-x' } elseif ($answer -match '^\s*s') { $console = 'series-s' }
Set-Content -LiteralPath $consoleFile -Value $console -Encoding UTF8
Write-Host "Saved: $console"

Write-Step '3/4  Building MandyMenu'
if ($NoBuild) {
    Write-Host 'Skipped (-NoBuild).'
} else {
    Write-Host 'The first build downloads Rust 1.98.1 and the libraries and can take 10-30 minutes.'
    Push-Location $root
    try { & cargo build --locked --release -p victory --features menu } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) {
        Stop-Setup 'The build failed. The error is above; copy it into the MandyMenu Discord if you need help.'
    }
}
if (-not (Test-Path (Join-Path $release 'victory.exe'))) {
    Stop-Setup "No $release\victory.exe yet. Run Setup-MandyMenu.cmd again without -NoBuild."
}

Write-Step '4/4  Direct3D 12 Agility SDK'
$d3d = Join-Path $release 'D3D12'
if (Test-Path (Join-Path $d3d 'D3D12Core.dll')) {
    Write-Host "Already in $d3d."
} else {
    # Microsoft's own package on nuget.org; victory.exe loads it from D3D12\ beside itself.
    $url = "https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/$agility/microsoft.direct3d.d3d12.$agility.nupkg"
    $zip = Join-Path $env:TEMP "mandymenu-d3d12-$agility.zip"
    $unpacked = Join-Path $env:TEMP "mandymenu-d3d12-$agility"
    Write-Host "Downloading the Agility SDK $agility from nuget.org (about 35 MB)."
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -Uri $url -OutFile $zip -UseBasicParsing
    Expand-Archive -LiteralPath $zip -DestinationPath $unpacked -Force
    $bin = Join-Path $unpacked 'build\native\bin\x64'
    $core = Join-Path $bin 'D3D12Core.dll'
    if (-not (Test-Path $core)) { Stop-Setup "The package has no D3D12Core.dll in build\native\bin\x64." }
    $signature = Get-AuthenticodeSignature -LiteralPath $core
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
        Stop-Setup 'D3D12Core.dll from the download is not signed by Microsoft; not using it.'
    }
    New-Item -ItemType Directory -Force $d3d | Out-Null
    Copy-Item (Join-Path $bin '*.dll') $d3d -Force
    Write-Host "Put in $d3d."
}

Write-Host ''
Write-Host 'Setup done.' -ForegroundColor Green
Write-Host 'Start the game with Start-MandyMenu.cmd and press F5 in game to open the menu.'
Write-Host "Your lists (vehicles.txt, locations.txt, items.txt) and the menu's settings.txt go in $data."
