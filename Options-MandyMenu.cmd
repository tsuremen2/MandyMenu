@echo off
rem Console profile (Series X / S), DLSS, ray tracing and safe mode for Start-MandyMenu.cmd.
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\options-mandymenu.ps1" %*
echo.
pause
