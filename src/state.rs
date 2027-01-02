use crate::config::Config;
use crate::messenger::SyncParamsChannels;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct ThreadInfo {
    pub title: String,
    pub unread: i64,
    pub ts: i64,
    pub preview: String,
    pub is_group: bool,
    pub avatar_url: Option<String>,
    pub watermark: i64,
    pub snippet_sender: String,
    pub subtype: String,
    pub member_count: i64,
    /// `ThreadType` LS (idx 9 de `LSDeleteThenInsertThread` da
    /// referência): 1=ONE_TO_ONE, 2=GROUP_THREAD, etc. 0 = desconhecido.
    pub thread_type: i64,
}

/// Rascunho de anexo em construção durante o sync: as calls LS de
/// anexo (blob/legacy/sticker/XMA/item/CTA/updates) chegam depois da
/// mensagem e em várias calls separadas; são fundidas por
/// `AttachmentFbid` (e thread/message) neste estado intermédio e só
/// convertidas para o formato do frontend quando ligadas à mensagem
/// certa (`messenger.rs::draft_to_attachments`).
#[derive(Clone, Default)]
pub struct AttachmentDraft {
    pub thread_key: String,
    pub message_id: String,
    pub fbid: String,
    pub index: i64,
    /// blob | legacy | sticker | xma | item
    pub source: String,
    pub attachment_type: i64,
    pub filename: String,
    pub playable_url: String,
    pub playable_mime: String,
    pub preview_url: String,
    pub preview_mime: String,
    pub preview_large_url: String,
    pub image_url: String,
    pub mime: String,
    pub width: i64,
    pub height: i64,
    pub size_bytes: i64,
    pub duration_ms: i64,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub source_text: String,
    /// URL externa já desembrulhada (`/l.php?u=`), só http(s).
    pub action_url: String,
    pub cta_title: String,
    pub favicon_url: String,
    pub body_text: String,
    pub caption_text: String,
    pub accessibility: String,
}

/// Intervalo de mensagens conhecido por thread
/// (`LSInsertNewMessageRange` / `LSUpdateExistingMessageRange`):
/// decide se vale a pena pedir histórico mais antigo (task 228).
#[derive(Clone, Default)]
pub struct ThreadRangeInfo {
    pub has_more_before: Option<bool>,
    pub has_more_after: Option<bool>,
    pub min_ts: i64,
    pub max_ts: i64,
    pub min_id: String,
    pub max_id: String,
}

#[derive(Clone, Default)]
pub struct ContactInfo {
    pub name: String,
    pub avatar_url: String,
}

#[derive(Clone, Default)]
pub struct ParticipantEntry {
    pub is_admin: bool,
    pub nickname: String,
    pub watermark: i64,
}

#[derive(Default)]
pub struct Inner {
    pub cookie: String,
    pub auth_state: String,
    pub auth_detail: String,
    pub threads: HashMap<String, ThreadInfo>,
    /// Teto de mensagens por thread aplicado no insert (requisito de
    /// memória, padrão IG: drain do excesso mais antigo).
    pub messages_by_thread: HashMap<String, Vec<Value>>,
    pub first_sync_done: bool,
    pub syncing: bool,
    // --- Sessão GraphQL/LightSpeed (jar de cookies + tokens web) ---
    pub jar_cookie: String,
    pub lsd: String,
    pub fb_dtsg: String,
    pub jazoest: String,
    pub req_counter: u64,
    pub device_id: String,
    pub schema_version: Option<i64>,
    /// Strings por canal do módulo `LSPlatformMessengerSyncParams`
    /// (mailbox/contact/e2ee) — nunca o objeto/array inteiro.
    pub sync_params: SyncParamsChannels,
    /// Cursor por database LS (1=mailbox, 2=contactos).
    pub cursors: HashMap<i64, Value>,
    /// Flag SendSyncParams do último bloco de cursor, por database.
    pub send_sync_params: HashMap<i64, bool>,
    /// Canal de sync do último bloco de cursor (V4 idx 9 / v3 idx 8).
    pub sync_channel: HashMap<i64, i64>,
    /// O bootstrap mais recente encontrou `USER_ID` na página.
    pub user_id_present: bool,
    /// O bootstrap mais recente detetou página de login/sem sessão.
    pub login_page: bool,
    pub contacts: HashMap<String, ContactInfo>,
    /// thread_key -> contact_id -> entrada de participante.
    pub thread_participants: HashMap<String, HashMap<String, ParticipantEntry>>,
    pub self_id: String,
    pub offline_counter: u64,
    /// Anexos em construção (fundidos por fbid), ainda não (ou já)
    /// ligados às mensagens em cache. Sobrevivem entre blocos do sync
    /// para anexos que chegam depois da mensagem.
    pub pending_attachments: Vec<AttachmentDraft>,
    /// Intervalos de mensagens por thread (hasMoreBefore/After).
    pub thread_ranges: HashMap<String, ThreadRangeInfo>,
    /// thread_key -> `thread.ts` aquando da última tentativa de
    /// fetch das mensagens mais recentes (task 228): evita repetir o
    /// pedido a cada abertura/paginação quando o servidor não devolve
    /// nada para esse `ts` (ex.: última atividade foi reação/admin).
    pub fetched_latest_at: HashMap<String, i64>,
    /// Threads cujo histórico mais antigo já foi tentado sem adicionar
    /// mensagens novas (fim do histórico conhecido).
    pub older_exhausted: HashSet<String>,
}

pub struct App {
    pub config: Config,
    pub inner: Mutex<Inner>,
    pub client: reqwest::blocking::Client,
    /// Stdio: canal do protocolo (stdout). Em HTTP fica por usar.
    pub stdout: Arc<Mutex<std::io::Stdout>>,
    /// HTTP/SSE: streams dos clientes ligados a /events.
    pub sse_clients: Arc<Mutex<Vec<TcpStream>>>,
}

impl App {
    pub fn new(config: Config) -> Arc<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("cliente HTTP (rustls) deve construir");
        let app = Arc::new(App {
            config,
            inner: Mutex::new(Inner {
                auth_state: "logged_out".to_string(),
                auth_detail: "cookie não importado".to_string(),
                ..Default::default()
            }),
            client,
            stdout: Arc::new(Mutex::new(std::io::stdout())),
            sse_clients: Arc::new(Mutex::new(Vec::new())),
        });
        app.load_cookie();
        app
    }

    fn load_cookie(&self) {
        if let Ok(raw) = std::fs::read_to_string(self.config.cookie_file()) {
            let cookie = raw.trim().to_string();
            // Só restaura como logged_in um cookie com formato válido
            // (c_user+xs): um cookie.txt corrupto/plantado não deve
            // declarar sessão.
            if crate::normalize::parse_messenger_cookie(&cookie).ok {
                let self_id = crate::normalize::cookie_value(&cookie, "c_user");
                let mut g = self.inner.lock().unwrap();
                g.cookie = cookie;
                g.self_id = self_id;
                g.auth_state = "logged_in".to_string();
                g.auth_detail = "sessão restaurada do cookie guardado".to_string();
            }
        }
    }

    pub fn auth_status(&self) -> Value {
        let g = self.inner.lock().unwrap();
        serde_json::json!({ "state": g.auth_state.clone(), "detail": g.auth_detail.clone() })
    }

    /// Emite um evento da bridge: NDJSON em stdio, `data:` em SSE (HTTP).
    pub fn broadcast(&self, event: Value) {
        if self.config.stdio {
            let line = format!(
                "{}\n",
                serde_json::json!({ "method": "event", "params": event })
            );
            let mut out = self.stdout.lock().unwrap();
            let _ = out.write_all(line.as_bytes());
            let _ = out.flush();
            return;
        }
        let line = format!("data: {}\n\n", event);
        let mut clients = self.sse_clients.lock().unwrap();
        clients.retain_mut(|stream| {
            stream.write_all(line.as_bytes()).is_ok() && stream.flush().is_ok()
        });
    }

    pub fn register_sse(&self, stream: TcpStream) {
        self.sse_clients.lock().unwrap().push(stream);
    }
}
