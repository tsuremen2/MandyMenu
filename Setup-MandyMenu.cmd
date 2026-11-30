@echo off
rem One-time setup for MandyMenu: builds it and asks where your game is. Safe to run again.
powershell.exe -NoLogo -NoProfile -STA -ExecutionPolicy Bypass -File "%~dp0scripts\setup-mandymenu.ps1" %*
echo.
pause
