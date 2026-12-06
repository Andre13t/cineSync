param(
    [int]$Port = 3000,
    [string]$PublicUrl = "",
    [string]$MediaDir = "",
    [switch]$Tunnel,
    [switch]$SkipWasmBuild
)

$ErrorActionPreference = "Stop"

Push-Location -LiteralPath $PSScriptRoot
try {
    if (-not $SkipWasmBuild) {
        Write-Host "==> Compilando frontend Rust -> WebAssembly (trunk build --release)..." -ForegroundColor Cyan
        Push-Location -LiteralPath (Join-Path $PSScriptRoot "crates\sync-wasm")
        trunk build --release
        if ($LASTEXITCODE -ne 0) {
            Pop-Location
            throw "Falha ao compilar sync-wasm com trunk."
        }
        Pop-Location
    }

    $argsList = @("run", "--release", "-p", "sync-server", "--", "--port", "$Port")
    if ($PublicUrl -ne "") {
        $argsList += @("--public-url", $PublicUrl)
    }
    if ($MediaDir -ne "") {
        $argsList += @("--media-dir", $MediaDir)
    }
    if ($Tunnel) {
        $argsList += @("--auto-tunnel")
    }

    Write-Host "==> Iniciando servidor local CineSync WASM na porta $Port..." -ForegroundColor Green
    & cargo @argsList
} finally {
    Pop-Location
}
