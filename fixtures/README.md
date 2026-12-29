# Fase 0 — estado da pesquisa e fixtures por capturar

## O que a pesquisa web estabeleceu (2026-12-29, sem HAR próprio)

- **O host mudou**: `messenger.com` web encerrou (abril 2026); a Meta
  redireciona para `facebook.com/messages`. Capturas têm de ser aí.
- **Cookie FB**: o modo facebook do mautrix-meta pede `datr, c_user, sb, xs`
  — `c_user`+`xs` sozinhos são o shorthand habitual, podem não bastar.
- **Bootstrap**: não é um login — a página traz a config embutida
  (`DTSGInitData`/`DTSGInitialData`, `lsd`, `jazoest`, spin, sync params LS).
- **Inbox/thread/send não são três queries GraphQL amigáveis**: tudo passa
  por `LSPlatformGraphQLLightspeedRequest` (POST `facebook.com/api/graphql/`,
  `doc_id` rotativo — o do mautrix-meta em dez/2026 é `9697184873702141`) que
  devolve tabelas LS executadas por uma VM Datascript, mais WebSocket DGW
  binário (`gateway.facebook.com/ws/lightspeed`) para realtime/tasks.
- **E2EE por omissão (desde dez/2023)**: chats 1:1 só são legíveis como
  device enrolado (ICDC/Signal/Labyrinth). Cookie+LS sozinho = plaintext
  apenas em chats não-upgraded; os restantes são blobs opacos.
- **Prior art mantida**: só o `mautrix/meta` (Go, AGPL) — fbchat,
  mautrix-facebook e facebook-chat-api estão mortos/arquivados.

**Veredicto: NO-GO para um cliente upstream completo em Rust** (seria
reimplementar bootstrap LS + VM Datascript + framing DGW + schema de
tabelas + stack ICDC/Signal — a superfície inteira do mautrix-meta, o Go).
GO condicional apenas para protótipo estreito: bootstrap → um sync LS →
listar/ler threads **não-encriptadas** → enviar texto como task LS →
threads E2EE como placeholder opaco. Decidir após a captura abaixo.

## Captura necessária (conta secundária, perfil browser fresco)

Sanitizar antes de commitar: valores de cookies, `fb_dtsg`/`lsd`, tokens,
IDs de utilizador/thread/mensagem → placeholders tipados. Ficar: nomes de
campos, tipos, estrutura. Incluir frames WebSocket (HAR simples pode
perder frames).

1. **Bootstrap**: GET inicial a `/messages` em facebook.com — onde vivem
   `fb_dtsg`, `lsd`, `jazoest`, spin, `__user`, versão; nomes de cookies
   enviados; redirect/checkpoint.
2. **Inbox**: chamadas `/api/graphql/` no load+scroll — `doc_id`,
   friendly name, chaves de variáveis (`database`, `epoch_id`,
   `sync_params`, `last_applied_cursor`, `version`), tabelas LS presentes
   (`LSUpsertInboxThreadsRange`, …), campos de cursor/paginação.
3. **Thread**: abrir thread antiga/não-encriptada e uma 1:1 E2EE; fetch de
   histórico ao fazer scroll-up; na E2EE, plaintext ou blob opaco?
4. **Send**: enviar sentinelas (`FASE0-SEND-1`) em cada tipo de thread —
   transporte (frame DGW vs POST), task/payload, OTID, ACK, eco recebido.
5. **E2EE**: handshake `web-chat-e2ee.facebook.com/ws/chat`? registo ICDC
   (`reg-e2ee.facebook.com`), docs `EB*`, prompt PIN/Secure Storage,
   backup encriptado fetch — veredicto definitivo por payload.
6. **Transporte/resync**: lista de WS (confirmar ausência de `edge-chat`
   legado), frames iniciais; reload duro — retoma de cursor/epoch ou
   resnapshot? (informa se o cliente Rust tem de persistir cursor+epoch).

Até 1–5 existirem como fixtures sanitizadas, nenhum `doc_id`, shape LS ou
mutação de envio se codifica — exatamente como o README declara.
