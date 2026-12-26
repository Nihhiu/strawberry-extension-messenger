# Strawberry Extension: Messenger (spike)

Experimental Strawberry extension spike for Messenger. It proves the cookie-login extension flow (import cookie -> local session -> login state -> clean removal) but **does not talk to Messenger for real yet**.

Provenance: extracted from [Nihhiu/Strawberry](https://github.com/Nihhiu/Strawberry) (`bridges/messenger` + shared `bridges/common` harness). License: GPL-3.0 (see `LICENSE`).

## Status (EN)

- **Spike / work in progress.** Not usable for real chats yet.
- **Login:** paste the `c_user` and `xs` cookies from messenger.com (DevTools -> Application -> Cookies). Both are required and stored only in the local session folder.
- **Current behaviour:** `/conversations` and `/conversations/:id/messages` return `[]`; send, edit and react return `501`. The served `/capabilities` is `[]` (zero capabilities), while `manifest.json` still declares `sendText` — an intentional, visible divergence until the upstream is validated.
- Zero runtime dependencies: Node 20+ built-in `fetch`; the release bundle is a single self-contained `server.mjs`.

## Estado (PT)

- **Spike / em desenvolvimento.** Ainda nao serve para conversas reais.
- **Login:** cola os cookies `c_user` e `xs` de messenger.com (DevTools -> Application -> Cookies). Ambos sao obrigatorios e ficam apenas na pasta de sessao local.
- **Comportamento atual:** `/conversations` e mensagens devolvem `[]`; envio, edicao e reacoes devolvem `501`. `/capabilities` servido e `[]`, enquanto o `manifest.json` declara `sendText` — divergencia intencional e visivel ate o upstream ser validado.

## Install (Strawberry catalog)

In Strawberry: **Settings -> Extensions -> Add extension -> Catalog and packages**, add the catalog URL that lists this extension, then install the package (`.zip`). The package contains `manifest.json`, bundled `server.mjs` and `LICENSE` at its root. Requires Strawberry desktop (sidecar packages run locally).

## Local development

```powershell
npm install
npm test        # runs test.mjs against a local fake base URL
npm run bundle  # builds self-contained build/server.mjs (esbuild)
npm start       # HTTP bridge on http://127.0.0.1:8794
```

Smoke-test stdio mode (used by the desktop supervisor):

```powershell
'{"id":1,"method":"health","params":{}}' | node build/server.mjs
# with STRAWBERRY_TRANSPORT=stdio STRAWBERRY_ACCOUNT_ID=test
```

Environment variables: `PORT` (8794), `STRAWBERRY_TRANSPORT=stdio`, `STRAWBERRY_SESSION_DIR` / `MESSENGER_SESSION_DIR`, `MESSENGER_API_BASE`.

## Session and removal

The bridge keeps the cookie in `session/cookie.txt` next to `server.mjs` (or `STRAWBERRY_SESSION_DIR`). `POST /auth/logout` clears it. To remove completely: stop the bridge, delete the session folder, and remove the extension in Strawberry. Manifest `sessionDirHint` is `.strawberry-bridges/sessions/` (the core may inject `STRAWBERRY_SESSION_DIR` pointing there).

## Next steps to leave the spike

1. Validate a Messenger upstream client against a mockable `MESSENGER_API_BASE`, as Instagram does.
2. Map threads/items into `normalize.mjs` (pure functions) and add tests.
3. Declare real capabilities in the manifest only once they work (including E2EE limits); then wire `send` and remove the `501`.

## Release and versioning

1. Bump the same version in `package.json` and `manifest.json`, update `package-lock.json` (`npm install`), commit.
2. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
3. GitHub Actions (`.github/workflows/release.yml`) runs `npm ci`, `npm test`, `npm run bundle`, verifies the tag matches `manifest.json`, builds `messenger-<version>.zip` (`manifest.json` + `server.mjs` + `LICENSE` at zip root, non-ZIP64) and publishes a GitHub Release.

## License

GPL-3.0. See `LICENSE`.
