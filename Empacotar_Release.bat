@echo off
setlocal
title CineSync WASM - Empacotar Release
cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0empacotar.ps1" %*
if errorlevel 1 (
    echo.
    echo ERRO durante o empacotamento.
    pause
    exit /b 1
)
echo.
pause
endlocal