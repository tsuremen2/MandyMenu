@echo off
rem Starts the game with MandyMenu on (run Setup-MandyMenu.cmd once first). F5 opens the menu in game.
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\start-mandymenu.ps1" %*
if errorlevel 1 (
    echo.
    pause
)
