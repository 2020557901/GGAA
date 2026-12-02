@echo off
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\Install-Runtime.ps1" -Runtime D3D12 %*
exit /b %errorlevel%
