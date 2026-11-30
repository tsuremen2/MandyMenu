# Change the launch options (console profile, DLSS, ray tracing, safe mode).
# Run it through Options-MandyMenu.cmd (double-click). Start-MandyMenu.cmd uses them.
. (Join-Path $PSScriptRoot 'mandymenu-options.ps1')
$options = Read-MandyOptions
while ($true) {
    Write-Host ''
    Write-Host 'MandyMenu launch options' -ForegroundColor Cyan
    for ($i = 0; $i -lt $MandyOptions.Count; $i++) {
        $o = $MandyOptions[$i]
        Write-Host ('  {0}  {1,-16} {2,-17}' -f ($i + 1), $o.Label, $options[$o.Name]) -NoNewline -ForegroundColor White
        Write-Host $o.Help -ForegroundColor DarkGray
    }
    Write-Host ''
    $answer = Read-Host 'Type a number to change it, or press Enter to save and close'
    if ($null -eq $answer -or $answer.Trim() -eq '') { break }
    $pick = 0
    if (-not [int]::TryParse($answer.Trim(), [ref]$pick) -or $pick -lt 1 -or $pick -gt $MandyOptions.Count) {
        Write-Host "Type 1 to $($MandyOptions.Count), or just Enter." -ForegroundColor Yellow
        continue
    }
    # Each pick moves to the option's next value, round to the first.
    $o = $MandyOptions[$pick - 1]
    $next = ([array]::IndexOf([string[]]$o.Values, [string]$options[$o.Name]) + 1) % $o.Values.Count
    $options[$o.Name] = $o.Values[$next]
}
Save-MandyOptions $options
Write-Host "Saved in $MandyLaunchFile. Start the game with Start-MandyMenu.cmd."
