# The launch options Start-MandyMenu.cmd uses, kept in Documents\MandyMenu\launch.txt.
# Dot-sourced by start-mandymenu.ps1 and options-mandymenu.ps1; change them with Options-MandyMenu.cmd.
$MandyData = Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'MandyMenu'
$MandyLaunchFile = Join-Path $MandyData 'launch.txt'

# name, the values it may take (the first is the default), what it is
$MandyOptions = @(
    @{ Name = 'console'; Values = 'series-x', 'series-s'; Label = 'Console profile'
       Help = 'series-s is lighter: lower resolution, smaller textures, less graphics memory' }
    @{ Name = 'dlss'; Values = 'auto', 'off', 'quality', 'balanced', 'performance', 'ultraperformance'; Label = 'DLSS'
       Help = 'NVIDIA cards with the Streamline runtime (docs\dlss.md); auto = quality when it is there' }
    @{ Name = 'raytracing'; Values = 'off', 'on'; Label = 'Ray tracing'
       Help = 'lit interiors, but about a third slower' }
    @{ Name = 'safe'; Values = 'off', 'on'; Label = 'Safe mode'
       Help = "slower but plainer emulator settings; try it when the game crashes" }
)
$MandyStreamlineDefault = 'C:\streamline-2.14.16'

function Read-MandyOptions {
    $options = @{ streamline = $MandyStreamlineDefault }
    foreach ($o in $MandyOptions) { $options[$o.Name] = $o.Values[0] }
    if (Test-Path -LiteralPath $MandyLaunchFile) {
        foreach ($line in Get-Content -LiteralPath $MandyLaunchFile) {
            if ($line -match '^\s*([a-z]+)\s*=\s*(.*?)\s*$') {
                $name, $value = $Matches[1], $Matches[2]
                $known = $MandyOptions | Where-Object { $_.Name -eq $name }
                if ($known -and $value -in $known.Values) { $options[$name] = $value }
                elseif ($name -eq 'streamline' -and $value) { $options[$name] = $value }
            }
        }
    }
    $options
}

function Save-MandyOptions([hashtable]$options) {
    New-Item -ItemType Directory -Force $MandyData | Out-Null
    $lines = @('# MandyMenu launch options: change them with Options-MandyMenu.cmd, or here.')
    foreach ($o in $MandyOptions) {
        $lines += "# $($o.Name): $($o.Values -join ', '). $($o.Help)"
        $lines += "$($o.Name)=$($options[$o.Name])"
    }
    $lines += '# streamline: the folder with NVIDIA''s Streamline 2.14.16 runtime (sl.interposer.dll), for DLSS'
    $lines += "streamline=$($options.streamline)"
    Set-Content -LiteralPath $MandyLaunchFile -Value $lines -Encoding UTF8
}
