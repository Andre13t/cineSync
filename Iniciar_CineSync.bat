@echo off
setlocal
title CineSync WASM - Servidor Local

cd /d "%~dp0"

set "PORT=3000"
set "SERVER_EXE=%~dp0target\release\sync-server.exe"
set "DIST_INDEX=%~dp0dist\index.html"
set "CF_LOCAL=%~dp0tools\cloudflared.exe"

if not exist "%DIST_INDEX%" (
    echo [1/2] Compilando frontend WebAssembly...
    pushd "%~dp0crates\sync-wasm"
    trunk build --release
    if errorlevel 1 (
        popd
        echo.
        echo ERRO: Falha ao compilar o WebAssembly com trunk.
        pause
        exit /b 1
    )
    popd
)

if not exist "%SERVER_EXE%" (
    echo [2/2] Compilando servidor Rust em modo release...
    cargo build --release -p sync-server
    if errorlevel 1 (
        echo.
        echo ERRO: Falha ao compilar sync-server.
        pause
        exit /b 1
    )
)

if /i not "%~1"=="--help" if /i not "%~1"=="-h" (
    if not exist "%CF_LOCAL%" (
        where cloudflared >nul 2>&1
        if errorlevel 1 (
            echo cloudflared.exe nao encontrado. Baixando executavel portatil oficial...
            powershell -NoProfile -Command "try { New-Item -ItemType Directory -Force -Path '%~dp0tools' | Out-Null; Invoke-WebRequest -Uri 'https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe' -OutFile '%CF_LOCAL%' -UseBasicParsing } catch { Write-Host 'Aviso: nao foi possivel baixar cloudflared agora (Wi-Fi/SSH continuara funcionando).' }"
        )
    )
)

echo Iniciando CineSync WASM em http://127.0.0.1:%PORT% ...
echo (Mantenha esta janela aberta enquanto assiste. Pressione Ctrl+C para encerrar.)
echo.

if /i not "%~1"=="--help" if /i not "%~1"=="-h" (
    start "" /b powershell -NoProfile -WindowStyle Hidden -Command "Start-Sleep -Milliseconds 1200; Start-Process 'http://127.0.0.1:%PORT%'"
)

"%SERVER_EXE%" --port %PORT% %*
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" (
    echo.
    echo O servidor foi encerrado com codigo %EXIT_CODE%.
    pause
)
endlocal