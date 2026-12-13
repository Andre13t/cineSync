@echo off
chcp 65001 >nul
setlocal
title CineSync WASM - Servidor Local

cd /d "%~dp0"

set "SERVER_EXE=%~dp0target\release\sync-server.exe"
set "DIST_INDEX=%~dp0dist\index.html"
set "CF_LOCAL=%~dp0tools\cloudflared.exe"
set "FF_LOCAL=%~dp0tools\ffmpeg.exe"
set "FP_LOCAL=%~dp0tools\ffprobe.exe"

if /i "%~1"=="--help" goto :check_build_help
if /i "%~1"=="-h" goto :check_build_help

if exist "%DIST_INDEX%" goto :check_server_exe
echo [1/2] Compilando frontend WebAssembly...
pushd "%~dp0crates\sync-wasm"
trunk build --release
if errorlevel 1 goto :wasm_err
popd

:check_server_exe
if exist "%SERVER_EXE%" goto :check_cf
echo [2/2] Compilando servidor Rust em modo release...
cargo build --release -p sync-server
if errorlevel 1 goto :server_err

:check_cf
if exist "%CF_LOCAL%" goto :check_ffmpeg
where cloudflared >nul 2>&1
if not errorlevel 1 goto :check_ffmpeg

echo cloudflared.exe nao encontrado. Baixando executavel portatil oficial...
powershell -NoProfile -Command "try { New-Item -ItemType Directory -Force -Path '%~dp0tools' | Out-Null; Invoke-WebRequest -Uri 'https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe' -OutFile '%CF_LOCAL%' -UseBasicParsing } catch { Write-Host 'Aviso: nao foi possivel baixar cloudflared agora - Wi-Fi/SSH continuara funcionando.' }"
echo.

:check_ffmpeg
if defined CINESYNC_SKIP_FFMPEG_DL goto :start_server
if exist "%FF_LOCAL%" if exist "%FP_LOCAL%" goto :start_server
where ffmpeg >nul 2>&1
if not errorlevel 1 goto :check_ffprobe_path
goto :download_ffmpeg

:check_ffprobe_path
where ffprobe >nul 2>&1
if not errorlevel 1 goto :start_server

:download_ffmpeg
echo ======================================================================
echo  [Compatibilidade Universal] FFmpeg / FFprobe nao encontrado.
echo  Baixando versao portatil oficial (~114 MB, apenas na 1a execucao)
echo  para habilitar:
echo   - Suporte a .mkv em Firefox, iOS/Safari, Brave, Linux e Smart TVs
echo   - Troca de canal de audio (Portugues/Ingles/etc) e legendas embutidas
echo ======================================================================
powershell -NoProfile -Command "try { New-Item -ItemType Directory -Force -Path '%~dp0tools' | Out-Null; $z = Join-Path $env:TEMP 'cinesync_ffmpeg.zip'; Invoke-WebRequest -Uri 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip' -OutFile $z -UseBasicParsing; Add-Type -AssemblyName System.IO.Compression.FileSystem; $a = [System.IO.Compression.ZipFile]::OpenRead($z); foreach ($e in $a.Entries) { if ($e.Name -eq 'ffmpeg.exe' -or $e.Name -eq 'ffprobe.exe') { [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e, (Join-Path '%~dp0tools' $e.Name), $true) } }; $a.Dispose(); Remove-Item $z -Force -ErrorAction SilentlyContinue; Write-Host 'FFmpeg e FFprobe portateis instalados com sucesso!' } catch { Write-Host 'Aviso: nao foi possivel baixar o FFmpeg agora - modo direto HTTP Range continuara funcionando para MP4/Chrome.' }"
echo.

:start_server
set "OPEN_FLAG=--open-browser"
if defined CINESYNC_NO_BROWSER set "OPEN_FLAG="

echo Iniciando CineSync WASM...
echo Mantenha esta janela aberta enquanto assiste. Pressione Ctrl+C para encerrar.
echo.

"%SERVER_EXE%" %OPEN_FLAG% %*
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" goto :failed
goto :done

:check_build_help
if not exist "%SERVER_EXE%" goto :server_missing
"%SERVER_EXE%" %*
goto :done

:wasm_err
popd
echo.
echo ERRO: Falha ao compilar o WebAssembly com trunk.
pause
exit /b 1

:server_err
echo.
echo ERRO: Falha ao compilar sync-server.
pause
exit /b 1

:server_missing
echo ERRO: Binario nao compilado ainda. Rode Iniciar_CineSync.bat sem argumentos primeiro.
pause
exit /b 1

:failed
echo.
echo O servidor foi encerrado com erro - codigo %EXIT_CODE%.
echo Verifique a mensagem acima antes de fechar esta janela.
echo.
pause
exit /b %EXIT_CODE%

:done
endlocal