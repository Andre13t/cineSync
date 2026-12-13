param(
    [switch]$SkipBuild,
    [switch]$SkipLinux
)

$ErrorActionPreference = "Stop"

Push-Location -LiteralPath $PSScriptRoot
try {
    if (-not $SkipBuild) {
        Write-Host "==> [1/4] Compilando frontend Rust -> WebAssembly (trunk build --release)..." -ForegroundColor Cyan
        Push-Location -LiteralPath (Join-Path $PSScriptRoot "crates\sync-wasm")
        trunk build --release
        if ($LASTEXITCODE -ne 0) {
            Pop-Location
            throw "Falha ao compilar sync-wasm."
        }
        Pop-Location

        Write-Host "==> [2/4] Compilando executavel Windows (x86_64) com WASM embutido..." -ForegroundColor Cyan
        cargo build --release -p sync-server
        if ($LASTEXITCODE -ne 0) {
            throw "Falha ao compilar sync-server para Windows."
        }

        if (-not $SkipLinux) {
            Write-Host "==> [3/4] Compilando executavel Linux estatico (x86_64-unknown-linux-musl)..." -ForegroundColor Cyan
            cargo build --release -p sync-server --target x86_64-unknown-linux-musl
            if ($LASTEXITCODE -ne 0) {
                throw "Falha ao compilar sync-server para Linux musl."
            }
        }
    }

    Write-Host "==> [4/4] Montando pacotes portateis (release_app\ e release_linux\)..." -ForegroundColor Green

    # ---------------- WINDOWS PACKAGE ----------------
    $winDir = Join-Path $PSScriptRoot "release_app"
    New-Item -ItemType Directory -Force -Path $winDir | Out-Null

    $winExe = Join-Path $PSScriptRoot "target\release\sync-server.exe"
    if (-not (Test-Path -LiteralPath $winExe)) {
        throw "Binario Windows nao encontrado em $winExe"
    }
    Copy-Item -LiteralPath $winExe -Destination (Join-Path $winDir "cinesync.exe") -Force

    $cfWin = Join-Path $PSScriptRoot "tools\cloudflared.exe"
    if (Test-Path -LiteralPath $cfWin) {
        Copy-Item -LiteralPath $cfWin -Destination (Join-Path $winDir "cloudflared.exe") -Force
    }

    $batLocal = @"
@echo off
chcp 65001 >nul
setlocal
title CineSync WASM - Servidor Local

cd /d "%~dp0"

if /i "%~1"=="--help" goto :run_help
if /i "%~1"=="-h" goto :run_help

if not exist "%~dp0cinesync.exe" goto :missing_exe

if exist "%~dp0cloudflared.exe" goto :check_ffmpeg
where cloudflared >nul 2>&1
if not errorlevel 1 goto :check_ffmpeg

echo cloudflared.exe nao encontrado. Baixando executavel portatil oficial...
powershell -NoProfile -Command "try { Invoke-WebRequest -Uri 'https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe' -OutFile '%~dp0cloudflared.exe' -UseBasicParsing } catch { Write-Host 'Aviso: nao foi possivel baixar cloudflared agora - Wi-Fi/SSH continuara funcionando.' }"
echo.

:check_ffmpeg
if defined CINESYNC_SKIP_FFMPEG_DL goto :start_server
if exist "%~dp0ffmpeg.exe" if exist "%~dp0ffprobe.exe" goto :start_server
if exist "%~dp0tools\ffmpeg.exe" if exist "%~dp0tools\ffprobe.exe" goto :start_server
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
powershell -NoProfile -Command "try { $z = Join-Path $env:TEMP 'cinesync_ffmpeg.zip'; Invoke-WebRequest -Uri 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip' -OutFile $z -UseBasicParsing; Add-Type -AssemblyName System.IO.Compression.FileSystem; $a = [System.IO.Compression.ZipFile]::OpenRead($z); foreach ($e in $a.Entries) { if ($e.Name -eq 'ffmpeg.exe' -or $e.Name -eq 'ffprobe.exe') { [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e, (Join-Path '%~dp0' $e.Name), $true) } }; $a.Dispose(); Remove-Item $z -Force -ErrorAction SilentlyContinue; Write-Host 'FFmpeg e FFprobe portateis instalados com sucesso!' } catch { Write-Host 'Aviso: nao foi possivel baixar o FFmpeg agora - modo direto HTTP Range continuara funcionando para MP4/Chrome.' }"
echo.

:start_server
set "OPEN_FLAG=--open-browser"
if defined CINESYNC_NO_BROWSER set "OPEN_FLAG="

echo Iniciando CineSync WASM...
echo Mantenha esta janela aberta enquanto assiste. Pressione Ctrl+C para encerrar.
echo.

"%~dp0cinesync.exe" %OPEN_FLAG% %*
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" goto :failed
goto :done

:run_help
"%~dp0cinesync.exe" %*
goto :done

:missing_exe
echo ERRO: cinesync.exe nao encontrado na pasta "%~dp0".
echo Extraia TODOS os arquivos do pacote .zip antes de executar.
echo.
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
"@

    $batPublic = @"
@echo off
setlocal
title CineSync WASM - Servidor + Link Publico

call "%~dp0Iniciar_Servidor.bat" --auto-tunnel %*
endlocal
"@

    $batLocal = $batLocal -replace "`r?`n", "`r`n"
    $batPublic = $batPublic -replace "`r?`n", "`r`n"
    [System.IO.File]::WriteAllText((Join-Path $winDir "Iniciar_Servidor.bat"), $batLocal, [System.Text.Encoding]::ASCII)
    [System.IO.File]::WriteAllText((Join-Path $winDir "Iniciar_Com_Link_Publico.bat"), $batPublic, [System.Text.Encoding]::ASCII)

    Write-Host ""
    Write-Host "Pacote Windows pronto em: $winDir" -ForegroundColor Green
    Get-ChildItem -LiteralPath $winDir | Format-Table Name, @{Label="Tamanho (MB)";Expression={[math]::Round($_.Length/1MB, 2)}} -AutoSize

    # ---------------- LINUX PACKAGE ----------------
    $linuxBin = Join-Path $PSScriptRoot "target\x86_64-unknown-linux-musl\release\sync-server"
    if (-not $SkipLinux -and (Test-Path -LiteralPath $linuxBin)) {
        $linuxDir = Join-Path $PSScriptRoot "release_linux"
        New-Item -ItemType Directory -Force -Path $linuxDir | Out-Null

        Copy-Item -LiteralPath $linuxBin -Destination (Join-Path $linuxDir "cinesync") -Force

        $cfLinux = Join-Path $PSScriptRoot "tools\cloudflared-linux"
        if (Test-Path -LiteralPath $cfLinux) {
            Copy-Item -LiteralPath $cfLinux -Destination (Join-Path $linuxDir "cloudflared") -Force
        }

        # Copy Linux scripts guaranteeing pure Unix LF (\n) line endings
        $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
        foreach ($scriptName in @("iniciar_servidor.sh", "iniciar_com_link_publico.sh")) {
            $srcScript = Join-Path $PSScriptRoot ("scripts\linux\" + $scriptName)
            if (Test-Path -LiteralPath $srcScript) {
                $content = [System.IO.File]::ReadAllText($srcScript) -replace "`r`n", "`n"
                [System.IO.File]::WriteAllText((Join-Path $linuxDir $scriptName), $content, $utf8NoBom)
            }
        }

        Write-Host "Pacote Linux (x86_64 estatico) pronto em: $linuxDir" -ForegroundColor Green
        Get-ChildItem -LiteralPath $linuxDir | Format-Table Name, @{Label="Tamanho (MB)";Expression={[math]::Round($_.Length/1MB, 2)}} -AutoSize
    }
} finally {
    Pop-Location
}
