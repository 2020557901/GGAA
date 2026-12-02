@echo off
setlocal
powershell.exe -NoProfile -STA -ExecutionPolicy Bypass -File "%~dp0scripts\Play-Whiplash.ps1" %*
exit /b %ERRORLEVEL%
