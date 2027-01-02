# Strawberry Extension: Messenger

Experimental Strawberry extension spike for Messenger, implemented in **Rust** as a standalone sidecar binary (`server.exe` on Windows) speaking Bridge v1.7 over **stdio (NDJSON)** and **HTTP/SSE** — same contract as the previous Node bridge, far lower memory (measured idle on Windows: ~13,5 MB working set / ~2,4 MB private vs ~62 MB WS / ~31 MB private for Node; binary ~2,3 MB).

Provenance: extracted from [Nihhiu/Strawberry](https://github.com/Nihhiu/Strawberry) (`bridges/messenger` + shared `bridges/common` harness); the Rust sidecar follows the same layout as the other official extensions. License: GPL-3.0 (see `LICENSE`).

## Status (EN)

- **Experimental and unofficial.** This bridge talks to Messenger through its web protocol. Chats, sending and read receipts work, but endpoints can change or expire the session and automation can put the account at risk. Use a secondary account.
- **Login:** click **Sign in on the web** in Strawberry (1.3.0 or newer) to log in at Facebook/Messenger and capture the `c_user` and `xs` cookies, or paste them manually (DevTools → Application → Cookies). Both are required and stored only in the local session folder (`cookie.txt`, written atomically).
- **Capabilities:** `sendText`, `readReceipts`. Conversations (DMs and groups), messages with pagination, sending, read receipts, groups/members, attachments and published links are supported. Edit, react, typing, delete and search return `501` (declared honestly); received media is listed but not downloaded.
- **Polling:** conversations and threads sync every 60 s (`MESSENGER_POLL_MS`); new incoming messages are emitted as `message.created` events. An expired or invalid session is reported as `SESSION_EXPIRED` instead of an empty inbox.

## Estado (PT)

- **Experimental e não-oficial.** Esta bridge fala com o Messenger através do protocolo web. Conversas, envio e confirmações de leitura funcionam, mas os endpoints podem mudar ou a sessão expirar e a automação pode pôr a conta em risco. Usa uma conta secundária.
- **Login:** clica em **Entrar na web** no Strawberry (1.3.0 ou mais recente) para iniciar sessão no Facebook/Messenger e obter os cookies `c_user` e `xs`, ou cola-os manualmente (DevTools → Application → Cookies). Ambos são obrigatórios e ficam apenas na pasta de sessão local (`cookie.txt`, escrita atómica).
- **Capacidades:** `sendText`, `readReceipts`. Conversas (DMs e grupos), mensagens com paginação, envio, confirmações de leitura, grupos/membros, anexos e publicações com links são suportados. Editar, reagir, typing, apagar e pesquisar devolvem `501` honesto; media recebida é listada mas não descarregada.
- **Polling:** conversas e threads sincronizam a cada 60 s (`MESSENGER_POLL_MS`); mensagens novas são emitidas como eventos `message.created`. Uma sessão expirada ou inválida é reportada como `SESSION_EXPIRED` em vez de uma inbox vazia.

## Install (Strawberry catalog)

In Strawberry: **Settings → Extensions → Add extension** and install Messenger from the official catalog (Strawberry desktop 1.2.0 or newer). The app picks the package for your platform automatically (Windows x64, Linux x64, macOS Intel or Apple Silicon); each package contains `manifest.json`, the binary (`server.exe` on Windows, `server` on Linux/macOS) and `LICENSE` at its root. A per-platform `.zip` can also be imported manually under advanced options. Requires Strawberry desktop (sidecar packages run locally; the core launches the binary over stdio).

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
3. GitHub Actions (`.github/workflows/release.yml`) verifies the tag matches both `manifest.json` and `Cargo.toml`, then a matrix job per platform (Windows x64, Linux x64, macOS Intel, macOS Apple Silicon) runs `cargo test`, builds the release binary for its target and uploads `messenger-<version>-<platform>.zip` (`manifest.json` + binary + `LICENSE` at zip root, non-ZIP64). A final job publishes the four packages in one GitHub Release.

Rollback: tag `v0.2.0` still holds the Node implementation.

## License

GPL-3.0. See `LICENSE`.
