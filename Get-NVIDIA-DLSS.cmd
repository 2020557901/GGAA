@echo off
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\Install-Runtime.ps1" -Runtime NVIDIA %*
exit /b %errorlevel%
