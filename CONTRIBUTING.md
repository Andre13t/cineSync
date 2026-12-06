# Contribuindo com o CineSync WASM

Obrigado pelo interesse em melhorar o **CineSync WASM**! Este é um projeto aberto e **não comercial** voltado para uso pessoal, estudo e colaboração da comunidade.

## Como você pode ajudar

- **Testar e abrir Issues**: encontrou algum problema com um `.mkv`, sincronia em chamada de voz, Windows ou Linux? Abra uma Issue informando o sistema operacional, navegador e passos para reproduzir.
- **Melhorias de UX e documentação**: sugestões para tornar o uso ainda mais simples para pessoas que não programam são sempre bem-vindas.
- **Código (Pull Requests)**: correções, otimizações do controlador PLL/NTP, suporte a codecs/legendas ou melhorias no player.

## Ambiente de desenvolvimento

Pré-requisitos:
- [Rust](https://rustup.rs/) (`rustc` e `cargo`)
- Target WebAssembly:
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- [Trunk](https://trunkrs.dev/) para compilar `crates/sync-wasm`:
  ```bash
  cargo install trunk
  ```

## Estrutura do código

- `crates/sync-core`: lógica compartilhada pura em Rust (relógio NTP, controlador PLL de 3 zonas, parser de `.mkv`/`.mp4`/`.srt`/YouTube/Drive e análise de reação). Compila para nativo e `wasm32`.
- `crates/sync-server`: servidor local em Axum + Tokio + WebSockets, proxy HTTP Range em chunks de 2 MiB, gerenciador de túnel público e embutimento do `dist/` via `build.rs`.
- `crates/sync-wasm`: frontend completo em Rust compilado para WebAssembly (`web-sys` + WebAudio + Canvas).

## Rodando testes e builds localmente

```bash
# 1. Compilar o frontend WebAssembly (gera dist/)
cd crates/sync-wasm && trunk build --release && cd ../..

# 2. Rodar testes unitários e de integração
cargo test -p sync-core -p sync-server

# 3. Compilar servidor com WASM embutido
cargo build --release -p sync-server
```

Para gerar os pacotes portáteis no Windows (`release_app/` e `release_linux/`), execute `Empacotar_Release.bat`.

## Licença das contribuições

Ao enviar um Pull Request, você concorda que sua contribuição seja distribuída sob os mesmos termos não comerciais descritos no arquivo `LICENSE` deste repositório.
