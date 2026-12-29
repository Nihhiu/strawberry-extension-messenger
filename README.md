# Strawberry Extension: Messenger (spike)

Experimental Strawberry extension spike for Messenger, implemented in **Rust** as a standalone sidecar binary (`server.exe` on Windows) speaking Bridge v1.7 over **stdio (NDJSON)** and **HTTP/SSE** — same contract as the previous Node bridge, far lower memory (measured idle on Windows: ~13,5 MB working set / ~2,4 MB private vs ~62 MB WS / ~31 MB private for Node; binary ~2,3 MB).

Provenance: extracted from [Nihhiu/Strawberry](https://github.com/Nihhiu/Strawberry) (`bridges/messenger` + shared `bridges/common` harness); Rust port mirrors `strawberry-extension-instagram`. License: GPL-3.0 (see `LICENSE`).

## Status (EN)

- **Spike / work in progress. Not usable for real chats yet.** No Messenger upstream has been validated, so this bridge deliberately does not fake conversations or sends.
- **Login:** paste the `c_user` and `xs` cookies from messenger.com (DevTools → Application → Cookies). Both are required; the cookie is validated lightly against the configured base, then stored only in the local session folder (`cookie.txt`, written atomically).
- **Current behaviour:** `/conversations` and `/conversations/:id/messages` return `[]`; send, edit and react return `501`. The served `/capabilities` is `[]` (zero capabilities), while `manifest.json` still declares `sendText` — an intentional, visible divergence until the upstream is validated.
- **Next step to leave the spike (Fase 0):** capture real web traffic (secondary test account, DevTools/HAR) and validate bootstrap/inbox/thread/send endpoints and the E2EE stance — see `fixtures/README.md`. Only then do read/sync and sending land (polling every 60 s, like Instagram).

## Estado (PT)

- **Spike / em desenvolvimento. Ainda não serve para conversas reais.** Nenhum upstream do Messenger foi validado, por isso esta bridge não finge conversas nem envios.
- **Login:** cola os cookies `c_user` e `xs` de messenger.com (DevTools → Application → Cookies). Ambos são obrigatórios; o cookie é validado levemente contra a base configurada e fica só na pasta de sessão local (`cookie.txt`, escrita atómica).
- **Comportamento atual:** `/conversations` e mensagens devolvem `[]`; envio, edição e reações devolvem `501`. `/capabilities` servido é `[]`, enquanto o `manifest.json` declara `sendText` — divergência intencional e visível até o upstream ser validado.
- **Próximo passo para sair do spike (Fase 0):** capturar tráfego web real (conta secundária de teste, DevTools/HAR) e validar bootstrap/inbox/thread/send e a posição E2EE — ver `fixtures/README.md`. Só então leitura/sync e envio entram (polling de 60 s, como o Instagram).

## Install (Strawberry catalog)

In Strawberry: **Settings → Extensions → Add extension → Catalog and packages**, add the catalog URL that lists this extension, then install the package (`.zip`) for your OS — Windows x64 (`server.exe`), Linux x64 and macOS arm64 (`server`) packages, each with `manifest.json` + binary + `LICENSE` at its root. The core restores the executable bit on Unix. (The catalog schema currently has a single package URL per extension, so per-OS selection in the catalog comes later — until then use the manual `.zip` import with the right platform package.) Requires Strawberry desktop (sidecar packages run locally; the core launches the binary over stdio).

## Local development

Requires a Rust toolchain (`cargo`).

```powershell
cargo test            # unit (incl. cookie/pagination parity) + HTTP/stdio integration vs a fake base URL
cargo build --release # target/release/server.exe (~2,3 MB)
cargo run             # HTTP bridge on http://127.0.0.1:8794
```

Smoke-test stdio mode (used by the desktop supervisor):

```powershell
$env:STRAWBERRY_TRANSPORT = "stdio"
'{"id":1,"method":"health","params":{}}' | cargo run --release
```

Environment variables: `PORT` (8794), `STRAWBERRY_TRANSPORT=stdio`, `STRAWBERRY_BRIDGE_TOKEN`, `STRAWBERRY_SESSION_DIR` / `MESSENGER_SESSION_DIR`, `MESSENGER_API_BASE`, `MESSENGER_POLL_MS` (60000).

## Session and removal

The bridge keeps the cookie in `cookie.txt` inside the session folder (`STRAWBERRY_SESSION_DIR`, else `MESSENGER_SESSION_DIR`, else `session/` next to the binary). `POST /auth/logout` clears the in-memory state and deletes **only** `cookie.txt` (the old Node bridge removed the whole session folder recursively; this is a deliberate, safer deviation). To remove completely: stop the bridge, delete the session folder, and remove the extension in Strawberry. Manifest `sessionDirHint` is `.strawberry-bridges/sessions/` (the core injects `STRAWBERRY_SESSION_DIR` pointing there).

## Release and versioning

1. Bump the same version in `Cargo.toml` and `manifest.json`, commit.
2. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
3. GitHub Actions (`.github/workflows/release.yml`) verifies the tag matches both `manifest.json` and `Cargo.toml`, then a matrix job per platform (Windows x64, Linux x64, macOS arm64) runs `cargo test`, builds the release binary for its target and uploads `messenger-<version>-<platform>.zip` (`manifest.json` + binary + `LICENSE` at zip root, non-ZIP64). A final job publishes all three packages in one GitHub Release.

Rollback: tag `v0.2.0` still holds the Node implementation.

## License

GPL-3.0. See `LICENSE`.
