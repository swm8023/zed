@echo off
pwsh.exe -NoLogo -NoProfile -File "%~dp0install-dev-zed.ps1" %*
if errorlevel 1 (
    pause
    exit /b 1
)
