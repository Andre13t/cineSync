@echo off
setlocal
title CineSync WASM - Servidor + Link Publico

call "%~dp0Iniciar_CineSync.bat" --auto-tunnel %*
endlocal