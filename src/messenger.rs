// Cliente do upstream real do Messenger web (LightSpeed/GraphQL) —
// isolado de propósito: se o protocolo mudar, troca-se só aqui.
//
// Protocolo reimplementado em Rust a partir do formato wire público
// ( GraphQL LSPlatformGraphQLLightspeedRequestQuery + steps ), sem
// copiar código de terceiros. Padrões da bridge: jar de cookies em
// memória, bootstrap de tokens da página, one-shot por pedido com snapshot
// sob lock (nunca segurar o lock durante a rede), offline id monotónico,
// broadcast só pós-first-sync.
use crate::error::{BridgeError, BridgeResult};
use crate::ls::{collect_calls_from_graphql, LsCall};
use crate::normalize::{
    build_message, cookie_value, initials_of, js_string, normalize_attachment, now_ms,
    MessageInput,
};
use crate::state::{App, AttachmentDraft, Inner, ParticipantEntry, ThreadInfo};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/155.0.0.0 Safari/537.36";
const DOC_ID: &str = "9697184873702141";
const FRIENDLY: &str = "LSPlatformGraphQLLightspeedRequestQuery";
const SESSION_PREFIX: &str = "SESSION_EXPIRED";
const MAX_CACHED_MESSAGES: usize = 100;

pub struct Bootstrapped {
    pub jar_cookie: String,
    pub lsd: String,
    pub fb_dtsg: String,
    pub jazoest: String,
    pub device_id: String,
    /// VersionID LS extraído por fonte canónica (preloader
    /// `adp_LSPlatformGraphQLLightspeedRequest*` ou módulo JS
    /// `LSVersion`); `schemaVersion` só como último fallback.
    pub schema_version: Option<i64>,
    /// Strings por canal de `LSPlatformMessengerSyncParams`.
    pub sync_params: SyncParamsChannels,
    /// `USER_ID` da página do bootstrap, se presente (só uso interno;
    /// o doctor reporta apenas `user_id_present`, nunca o valor).
    pub user_id: Option<String>,
}

/// Strings por canal do módulo de config
/// `LSPlatformMessengerSyncParams{mailbox,contact,e2ee}` da página:
/// cada canal é já uma string JSON serializada na origem. No payload
/// GraphQL `sync_params` é essa string ou é omitido — nunca o
/// objeto/array de config inteiro.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SyncParamsChannels {
    pub mailbox: Option<String>,
    pub contact: Option<String>,
    pub e2ee: Option<String>,
}

impl SyncParamsChannels {
    pub fn is_empty(&self) -> bool {
        self.mailbox.is_none() && self.contact.is_none() && self.e2ee.is_none()
    }

    /// Nomes dos canais presentes (só nomes — o doctor imprime isto).
    pub fn present_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.mailbox.is_some() {
            names.push("mailbox");
        }
        if self.contact.is_some() {
            names.push("contact");
        }
        if self.e2ee.is_some() {
            names.push("e2ee");
        }
        names
    }

    /// Canal -> string: 1=mailbox, 2=contact, 0=e2ee (referência:
    /// db1/mailbox, db2+db95/contact, db104/e2ee-canal-0).
    pub fn for_channel(&self, channel: i64) -> Option<&str> {
        match channel {
            1 => self.mailbox.as_deref(),
            2 => self.contact.as_deref(),
            0 => self.e2ee.as_deref(),
            _ => None,
        }
    }
}

/// Opções de forma do POST LS. Default = forma atual da bridge
/// (`requestPayload` string, `requestType` número, origin do
/// `api_base`). As variantes só são usadas pelo doctor (dev-only);
/// o caminho normal nunca as ativa.
#[derive(Clone, Default)]
pub(crate) struct LsPostOptions {
    /// `requestPayload` como objeto JSON em vez de string serializada.
    pub payload_as_object: bool,
    /// `requestType` como string em vez de número.
    pub request_type_as_string: bool,
    /// Host de `Origin`/`Referer` diferente do host do POST (doctor).
    pub origin_override: Option<String>,
}

/// Resultado cru de um POST LS: estado HTTP + calls, ou erro GraphQL
/// sanitizado. `post_ls` mapeia isto nos `BridgeError` habituais;
/// o doctor lê o outcome sem perder o status nem a mensagem.
pub(crate) struct LsPostOutcome {
    pub http_status: u16,
    pub calls: Vec<LsCall>,
    /// Mensagem de erro GraphQL sanitizada (`errors[]`), se houve.
    pub error_message: Option<String>,
    /// O upstream rejeitou a sessão (401/403/página de login):
    /// `post_ls` converte em `SESSION_EXPIRED`.
    pub session_expired: bool,
}

/// Resumo booleano do bootstrap para o doctor (valores internos —
/// tokens/`sync_params` — só servem para montar variantes, nunca
/// são impressos; `sync_params_channels` sai só pelos nomes).
pub(crate) struct DoctorBootstrap {
    pub cookie_present: bool,
    pub fb_dtsg_present: bool,
    pub lsd_present: bool,
    pub jar_present: bool,
    pub device_id_present: bool,
    pub user_id_present: bool,
    pub login_page: bool,
    pub version_present: bool,
    pub schema_version: Option<i64>,
    pub sync_params_channels: SyncParamsChannels,
    pub datr_present: bool,
    pub cookie_count: usize,
    /// O bootstrap correu sem erro de sessão/rede (o snapshot é
    /// devolvido mesmo em falha, para o doctor reportar booleanos).
    pub bootstrap_ok: bool,
    pub bootstrap_error_status: Option<u16>,
    pub bootstrap_error: Option<String>,
}

fn session_expired(status: u16) -> BridgeError {
    BridgeError::session_expired(status)
}

fn looks_like_login_page(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('<')
        && (text.contains("not-logged-in")
            || text.contains("<!DOCTYPE")
            || text.contains("<html"))
}

fn snippet_of(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Limites da extração de erros GraphQL: texto útil sem despejar a
/// resposta upstream inteira (nem segredos) na mensagem da bridge.
const MAX_ERROR_FIELD_CHARS: usize = 240;
const MAX_GRAPHQL_ERROR_CHARS: usize = 1200;

/// Chaves cujo valor NUNCA sai inteiro: `<chave>=<valor>` /
/// `<chave>:<valor>` (com ou sem aspas à volta) é redigido. Comparação
/// ASCII case-insensitive sobre os bytes (índices preservados).
const SENSITIVE_ERROR_KEYS: &[&str] = &[
    "access_token",
    "accesstoken",
    "authorization",
    "cookie",
    "c_user",
    "csrftoken",
    "fb_dtsg",
    "jazoest",
    "lsd",
    "password",
    "secret",
    "token",
    "xs",
];

fn redact_sensitive_assignments(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
    // Spans (início da chave, início do valor, fim do valor).
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    for key in SENSITIVE_ERROR_KEYS {
        let kb = key.as_bytes();
        if kb.is_empty() || kb.len() > lower.len() {
            continue;
        }
        for start in 0..=lower.len() - kb.len() {
            if &lower[start..start + kb.len()] != kb {
                continue;
            }
            // Antes da chave não pode vir [A-Za-z0-9_]: "tokens"/"mytoken"
            // não são atribuições da chave.
            if start > 0 {
                let p = bytes[start - 1];
                if p.is_ascii_alphanumeric() || p == b'_' {
                    continue;
                }
            }
            // Depois da chave: espaços/aspas e um separador = ou :.
            let mut i = start + kb.len();
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'"' | b'\'') {
                i += 1;
            }
            if i >= bytes.len() || !matches!(bytes[i], b'=' | b':') {
                continue;
            }
            i += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'"' | b'\'') {
                i += 1;
            }
            let value_start = i;
            while i < bytes.len()
                && !matches!(
                    bytes[i],
                    b' ' | b'\t' | b';' | b',' | b'&' | b'"' | b'\'' | b')' | b']' | b'}' | b'>'
                )
            {
                i += 1;
            }
            if i > value_start {
                spans.push((start, value_start, i));
            }
        }
    }
    if spans.is_empty() {
        return text.to_string();
    }
    spans.sort();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    let mut covered_until = 0usize;
    for (start, value_start, value_end) in spans {
        if start < covered_until {
            continue; // sobreposição com uma redação anterior
        }
        out.push_str(&text[pos..value_start]);
        out.push_str("<redacted>");
        pos = value_end;
        covered_until = value_end;
    }
    out.push_str(&text[pos..]);
    out
}

/// Redige valores opacos longos (>= 40 chars de token, ou >= 16 dígitos
/// seguidos): são tokens/ids, nunca texto de erro legível.
fn redact_long_opaque(text: &str) -> String {
    fn is_token_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '/' | '=' | '.' | '-')
    }
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.is_empty() {
            return;
        }
        let digits_only = run.chars().all(|c| c.is_ascii_digit());
        if run.chars().count() >= 40 || (digits_only && run.chars().count() >= 16) {
            out.push_str("<redacted>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if is_token_char(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// Sanitização completa de texto de erro upstream: colapsa whitespace
/// (sem quebras de linha/log-injection), redige valores de chaves
/// sensíveis e tokens opacos longos, e trunca. Nunca devolve cookies,
/// tokens ou valores longos opacos.
pub(crate) fn sanitize_error_text(raw: &str) -> String {
    sanitize_error_text_limited(raw, MAX_ERROR_FIELD_CHARS)
}

pub(crate) fn sanitize_error_text_limited(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = redact_sensitive_assignments(&collapsed);
    let redacted = redact_long_opaque(&redacted);
    truncate_chars(&redacted, max_chars)
}

/// Snippet de corpo upstream (HTML/JSON não parseável) já sanitizado.
fn sanitized_snippet(text: &str, n: usize) -> String {
    sanitize_error_text(&snippet_of(text, n))
}

/// Valor escalar de um detalhe de erro (string sanitizada ou
/// número/bool como está). Objetos/arrays não entram como valor: as
/// chaves deles são listadas à parte, sem os valores.
fn error_detail_value(v: &Value, max_chars: usize) -> Option<String> {
    match v {
        Value::String(s) => {
            let s = sanitize_error_text_limited(s, max_chars);
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Primeira ocorrência escalar de `key` em `sources` (o próprio erro,
/// depois `extensions`, depois `error_data`).
fn find_error_detail<'a>(sources: &[&'a Value], key: &str) -> Option<&'a Value> {
    sources.iter().find_map(|s| {
        s.as_object()
            .and_then(|o| o.get(key))
            .filter(|v| matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_)))
    })
}

/// Detalhes estruturados de UM erro GraphQL, formatados como
/// `chave=valor` separados por `; ` a seguir à mensagem principal.
fn graphql_error_details(e: &Value, primary_sanitized: &str) -> Vec<String> {
    let mut sources: Vec<&Value> = vec![e];
    if let Some(ext) = e.get("extensions") {
        sources.push(ext);
    }
    if let Some(ed) = e.get("error_data") {
        sources.push(ed);
    }
    // Ordem de procura: do mais específico ao genérico. `description`
    // repetindo a mensagem principal é omitida (evita duplicar).
    const DETAIL_KEYS: &[&str] = &[
        "summary",
        "description",
        "api_error_code",
        "error_subcode",
        "code",
        "error_code",
        "subcode",
        "debug_info",
        "error_type",
        "severity",
    ];
    let mut details: Vec<String> = Vec::new();
    for key in DETAIL_KEYS {
        let Some(raw) = find_error_detail(&sources, key) else {
            continue;
        };
        let limit = if *key == "debug_info" { 180 } else { 140 };
        let Some(val) = error_detail_value(raw, limit) else {
            continue;
        };
        if val == primary_sanitized {
            continue;
        }
        details.push(format!("{key}={val}"));
    }
    // Chaves de extensions sem valor exposto: só os NOMES (os valores
    // podem ser ids/tokens — ex.: fbtrace_id não sai).
    if let Some(ext_keys) = e.get("extensions").and_then(|x| x.as_object()) {
        let unknown: Vec<String> = ext_keys
            .keys()
            .filter(|k| !DETAIL_KEYS.contains(&k.as_str()))
            .map(|k| truncate_chars(&sanitize_error_text_limited(k, 40), 40))
            .filter(|k| !k.is_empty())
            .collect();
        if !unknown.is_empty() {
            details.push(format!("extensions_keys=[{}]", unknown.join(",")));
        }
    }
    details
}

/// Mensagem sanitizada de `errors[]` (até 3 erros com detalhes
/// `code`/`summary`/`api_error_code`/`error_subcode`/`debug_info`/
/// `extensions` relevantes). Devolve `None` sem erros. A mensagem
/// principal continua em primeiro — quem só lia a 1.ª frase continua
/// a lê-la; os detalhes vão entre `[ ]` a seguir.
fn graphql_error_message(v: &Value) -> Option<String> {
    let errors = v.get("errors")?.as_array()?;
    if errors.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for e in errors.iter().take(3) {
        let primary_raw = ["message", "error_message", "description", "error"]
            .iter()
            .find_map(|k| e.get(*k).and_then(|m| m.as_str()))
            .filter(|m| !m.trim().is_empty());
        let primary = match primary_raw {
            Some(m) => sanitize_error_text(m),
            None => {
                // Sem campo de texto: serialização compacta sanitizada
                // (o comportamento antigo), agora sem segredos nem
                // valores opacos longos.
                let s = sanitize_error_text(&e.to_string());
                if s.is_empty() {
                    continue;
                }
                s
            }
        };
        if primary.is_empty() {
            continue;
        }
        let details = graphql_error_details(e, &primary);
        if details.is_empty() {
            parts.push(primary);
        } else {
            parts.push(format!("{primary} [{}]", details.join("; ")));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut joined = parts.join(" | ");
    if errors.len() > 3 {
        joined.push_str(&format!(" (+{} more)", errors.len() - 3));
    }
    Some(truncate_chars(&joined, MAX_GRAPHQL_ERROR_CHARS))
}

/// Meta jazoest = "2" + soma dos char codes de fb_dtsg.
fn jazoest_of(fb_dtsg: &str) -> String {
    let sum: u32 = fb_dtsg.encode_utf16().map(u32::from).sum();
    format!("2{sum}")
}

fn base36(mut n: u64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Procura o primeiro needle e lê o token a seguir (tolerante a JSON
/// escapado \"...\" e a JSON puro "...").
fn extract_token(html: &str, needles: &[&str]) -> String {
    for needle in needles {
        if let Some(idx) = html.find(needle) {
            let rest = &html[idx + needle.len()..];
            let token: String = rest
                .chars()
                .skip_while(|c| *c == '"' || *c == '\\')
                .take_while(|c| *c != '"' && *c != '\\')
                .collect();
            if !token.is_empty() {
                return token;
            }
        }
    }
    String::new()
}

fn extract_lsd(html: &str) -> String {
    extract_token(
        html,
        &[
            "\"LSD\",[],{\"token\":\"",
            "\\\"LSD\\\",[],{\\\"token\\\":\\\"",
            "\"lsd\":\"",
            "\\\"lsd\\\":\\\"",
        ],
    )
}

fn extract_fb_dtsg(html: &str) -> String {
    // Canónico da referência: `DTSGInitData.token` (é o que vai para
    // `fb_dtsg` no caminho FB). `DTSGInitialData` e os needles
    // genéricos ficam como fallback histórico, por esta ordem.
    extract_token(
        html,
        &[
            "DTSGInitData\",[],{\"token\":\"",
            "DTSGInitData\\\",[],{\\\"token\\\":\\\"",
            "\"DTSGInitData\":{\"token\":\"",
            "DTSGInitialData\",[],{\"token\":\"",
            "DTSGInitialData\\\",[],{\\\"token\\\":\\\"",
            "\"dtsg\":{\"token\":\"",
            "\"fb_dtsg\":\"",
            "\\\"fb_dtsg\\\":\\\"",
        ],
    )
}

fn extract_device_id(html: &str) -> String {
    // Canónico da referência: `MqttWebDeviceID.clientID`. Fallbacks
    // históricos (`clientID` genérico, `deviceId`/`device_id`) só se
    // o módulo não estiver na página; pseudo UUID gerado só quando
    // mais nada existe (ver bootstrap_tokens_for).
    extract_token(
        html,
        &[
            "MqttWebDeviceID\",[],{\"clientID\":\"",
            "MqttWebDeviceID\\\",[],{\\\"clientID\\\":\\\"",
            "\"clientID\":\"",
            "\\\"clientID\\\":\\\"",
            "\"deviceId\":\"",
            "\\\"deviceId\\\":\\\"",
            "\"device_id\":\"",
            "\\\"device_id\\\":\\\"",
        ],
    )
}

/// `USER_ID` da página (módulo `CurrentUserInitialData` na referência):
/// aceita forma pura (`"USER_ID":"123"`, `"USER_ID":123`) e escapada
/// (`\"USER_ID\":\"123\"`). Devolve os dígitos como string.
fn extract_user_id(html: &str) -> Option<String> {
    let mut from = 0usize;
    while let Some(rel) = html[from..].find("USER_ID") {
        let start = from + rel + "USER_ID".len();
        let rest = &html[start..];
        let rest = rest.trim_start_matches(|c| {
            c == '"' || c == '\\' || c == ':' || matches!(c, ' ' | '\t' | '\r' | '\n')
        });
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return Some(digits);
        }
        from = start;
    }
    None
}

/// URL final (após redirects) aponta para login/checkpoint =
/// página sem sessão autenticada.
fn final_url_is_login(final_url: &str) -> bool {
    let u = final_url.to_ascii_lowercase();
    u.contains("login.php")
        || u.contains("/login?")
        || u.contains("/login/")
        || u.contains("/checkpoint")
}

fn parse_digits_i64(digits: &str) -> Option<i64> {
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i64>().ok().filter(|n| *n > 0)
}

/// Dígitos a seguir à palavra `word` em `text[from..limit]`, saltando
/// separadores de JSON puro ou escapado (`"`, `\`, `:`, `=`, espaços) —
/// cobre `"version":123`, `"version":"123"`, `\"version\":123` e
/// `exports="<dígitos>"` com o mesmo scanner.
fn digits_after_word(text: &str, word: &str, from: usize, limit: usize) -> Option<i64> {
    let limit = limit.min(text.len());
    let mut from = from;
    while from < limit {
        let Some(rel) = text[from..limit].find(word) else {
            return None;
        };
        let at = from + rel;
        let rest = &text[at + word.len()..limit];
        let rest = rest.trim_start_matches(|c| {
            c == '"' || c == '\\' || c == ':' || c == '=' || matches!(c, ' ' | '\t' | '\r' | '\n')
        });
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Some(n) = parse_digits_i64(&digits) {
            return Some(n);
        }
        // Ocorrência sem número válido (ex.: outra chave parecida ou
        // version:0) não é a fonte: continua na próxima ocorrência.
        from = at + word.len();
    }
    None
}

/// Desfaz UMA camada de escape tipo string JSON (`\"` -> `"`,
/// `\\` -> `\`, `\/` -> `/`) numa passagem esquerda->direita. Usado só
/// como passe de recurso sobre a página (preloader/`sync_params` embutidos
/// como string JSON escapada falham o parse cru).
fn unescape_one_layer(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// VersionID do preloader embutido na página: marcador
/// `adp_LSPlatformGraphQLLightspeedRequest*` -> `variables.requestPayload`
/// -> campo `version` (dígitos crus, para não perder precisão).
fn version_from_preloader(text: &str) -> Option<i64> {
    let mut from = 0usize;
    while let Some(rel) = text[from..].find("adp_LSPlatformGraphQLLightspeedRequest") {
        let marker = from + rel;
        let after_marker = marker + "adp_LSPlatformGraphQLLightspeedRequest".len();
        let window_end = (marker + 65_536).min(text.len());
        // Preferir o `version` dentro do requestPayload do preloader.
        if let Some(rp_rel) = text[after_marker..window_end].find("requestPayload") {
            let rp = after_marker + rp_rel;
            let rp_limit = (rp + 16_384).min(window_end);
            if let Some(v) = digits_after_word(text, "version", rp, rp_limit) {
                return Some(v);
            }
        }
        if let Some(v) = digits_after_word(text, "version", after_marker, window_end) {
            return Some(v);
        }
        from = after_marker;
    }
    None
}

/// VersionID do módulo JS `LSVersion` (`__d("LSVersion"... exports="<dígitos>"`).
fn version_from_lsversion_module(text: &str) -> Option<i64> {
    let mut from = 0usize;
    while let Some(rel) = text[from..].find("LSVersion") {
        let at = from + rel;
        let window_end = (at + 8_192).min(text.len());
        if let Some(v) = digits_after_word(text, "exports", at, window_end) {
            return Some(v);
        }
        from = at + "LSVersion".len();
    }
    None
}

/// Fallback histórico: campo `schemaVersion` (com ou sem aspas à volta
/// dos dígitos, JSON puro ou escapado). Só último recurso — a
/// referência atual não o usa como fonte do VersionID.
fn version_from_schema_version(text: &str) -> Option<i64> {
    digits_after_word(text, "schemaVersion", 0, text.len())
}

/// VersionID LS canónico: preloader `adp_LSPlatformGraphQLLightspeedRequest*`
/// ou módulo `LSVersion` (com passe sobre a camada desescaped quando a
/// página traz o preloader como string JSON escapada); só como último
/// fallback `schemaVersion`. Devolve `None` quando não há versão
/// não-zero — o caller NUNCA deve enviar `version: 0` silenciosamente.
fn extract_ls_version(html: &str) -> Option<i64> {
    if let Some(v) = version_from_preloader(html) {
        return Some(v);
    }
    if let Some(v) = version_from_lsversion_module(html) {
        return Some(v);
    }
    let unescaped = unescape_one_layer(html);
    if unescaped != html {
        if let Some(v) = version_from_preloader(&unescaped) {
            return Some(v);
        }
        if let Some(v) = version_from_lsversion_module(&unescaped) {
            return Some(v);
        }
    }
    version_from_schema_version(html)
        .or_else(|| version_from_schema_version(&unescaped))
}

/// Nome histórico mantido (chamadas/testes existentes): agora delega no
/// extractor canónico do VersionID LS.
fn extract_schema_version(html: &str) -> Option<i64> {
    extract_ls_version(html)
}

/// Página sem sessão autenticada? Status 401/403, redirect final para
/// login/checkpoint, ou `USER_ID:"0"`. Um `USER_ID` não-zero presente
/// é sinal explícito positivo e sobrepõe-se aos marcadores genéricos
/// de HTML (que uma página autenticada também tem). Sem `USER_ID`,
/// volta a heurística antiga (só sem token: HTML de login sem `fb_dtsg`).
fn bootstrap_login_page(
    status: u16,
    final_url: &str,
    user_id: Option<&str>,
    html: &str,
    fb_dtsg: &str,
) -> bool {
    if status == 401 || status == 403 {
        return true;
    }
    if final_url_is_login(final_url) {
        return true;
    }
    match user_id {
        Some("0") => true,
        Some(_) => false,
        None => fb_dtsg.is_empty() && looks_like_login_page(html),
    }
}

/// Lê o primeiro objeto/array JSON balanceado a partir de `from`,
/// sem passar de `limit` (string-aware: chaves dentro de strings não
/// contam). O limite evita scans O(n) repetidos sobre a página inteira
/// quando um `{` escapado nunca fecha na forma crua.
fn balanced_json_from_limited(html: &str, from: usize, limit: usize) -> Option<Value> {
    let bytes = html.as_bytes();
    let limit = limit.min(bytes.len());
    let mut i = from.min(limit);
    while i < limit && bytes[i] != b'{' && bytes[i] != b'[' {
        i += 1;
    }
    if i >= limit {
        return None;
    }
    let start = i;
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut esc = false;
    while i < limit {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return serde_json::from_str(&html[start..=i]).ok();
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Canais de `LSPlatformMessengerSyncParams` a partir de um valor já
/// parseado: objeto com chaves `mailbox`/`contact`/`e2ee` (valor string
/// fica como está; valor objeto/array é serializado para string JSON;
/// string contendo JSON com essas chaves é interpretada uma vez).
fn channels_from_value(v: &Value) -> SyncParamsChannels {
    let mut out = SyncParamsChannels::default();
    match v {
        Value::Object(map) => {
            let take = |key: &str, slot: &mut Option<String>| {
                if slot.is_some() {
                    return;
                }
                match map.get(key) {
                    Some(Value::String(s)) if !s.is_empty() => *slot = Some(s.clone()),
                    Some(other @ (Value::Object(_) | Value::Array(_))) => {
                        *slot = Some(other.to_string());
                    }
                    _ => {}
                }
            };
            take("mailbox", &mut out.mailbox);
            take("contact", &mut out.contact);
            take("e2ee", &mut out.e2ee);
            out
        }
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(inner) => channels_from_value(&inner),
            Err(_) => SyncParamsChannels::default(),
        },
        _ => SyncParamsChannels::default(),
    }
}

/// Procura os canais por canal no texto dado: objeto de config a seguir
/// ao marcador `LSPlatformMessengerSyncParams` (saltando o array de deps
/// `[]` do tuplo SSJS — é esse o objeto que contém as chaves), com
/// fallback para o objeto que contém `"mailbox"` quando não há marcador.
fn sync_channels_in_text(text: &str) -> SyncParamsChannels {
    let mut from = 0usize;
    while let Some(rel) = text[from..].find("LSPlatformMessengerSyncParams") {
        let marker = from + rel;
        let mut scan = marker + "LSPlatformMessengerSyncParams".len();
        let limit = (marker + 32_768).min(text.len());
        while scan < limit {
            let Some(brel) = text[scan..limit].find('{') else {
                break;
            };
            let pos = scan + brel;
            if let Some(v) = balanced_json_from_limited(text, pos, limit) {
                let channels = channels_from_value(&v);
                if !channels.is_empty() {
                    return channels;
                }
            }
            scan = pos + 1;
        }
        from = marker + "LSPlatformMessengerSyncParams".len();
    }
    // Fallback sem marcador: objeto que contém a chave "mailbox".
    let mut from = 0usize;
    while let Some(rel) = text[from..].find("\"mailbox\"") {
        let at = from + rel;
        if let Some(start) = text[..at].rfind('{') {
            if at - start <= 1_024 {
                let limit = (start + 8_192).min(text.len());
                if let Some(v) = balanced_json_from_limited(text, start, limit) {
                    let channels = channels_from_value(&v);
                    if !channels.is_empty() {
                        return channels;
                    }
                }
            }
        }
        from = at + "\"mailbox\"".len();
    }
    SyncParamsChannels::default()
}

/// Extrai as três strings de canal de `LSPlatformMessengerSyncParams`
/// (forma pura primeiro; forma escapada como string JSON via passe de
/// desescape de uma camada). Nunca devolve o config inteiro — só as
/// strings `mailbox`/`contact`/`e2ee` presentes.
fn extract_sync_params_channels(html: &str) -> SyncParamsChannels {
    let raw = sync_channels_in_text(html);
    if !raw.is_empty() {
        return raw;
    }
    let unescaped = unescape_one_layer(html);
    if unescaped == html {
        return raw;
    }
    sync_channels_in_text(&unescaped)
}

static UUID_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn pseudo_uuid() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let c = UUID_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, std::sync::atomic::Ordering::Relaxed);
    let mut x = n ^ c ^ (std::process::id() as u64).wrapping_mul(0x2545_f491_4f6c_dd1d);
    let mut bytes = [0u8; 16];
    for b in bytes.iter_mut() {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *b = (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// (now_ms << 22) | random22 — o web ordena por offline_threading_id.
fn offline_candidate(now: i64, rand22: u64) -> u64 {
    ((now.max(0) as u64) << 22) | (rand22 & 0x3f_ffff)
}

fn origin_of(api_base: &str) -> String {
    api_base.trim_end_matches('/').to_string()
}

fn absorb_into_jar(jar: &str, headers: &reqwest::header::HeaderMap) -> String {
    let mut parts: Vec<String> = jar
        .split(';')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    for v in headers.get_all(reqwest::header::SET_COOKIE).iter() {
        let Ok(s) = v.to_str() else { continue };
        let kv = s.split(';').next().unwrap_or("").trim().to_string();
        if let Some(eq) = kv.find('=') {
            let name = &kv[..eq];
            parts.retain(|p| !p.starts_with(&format!("{name}=")));
            if !kv[eq + 1..].is_empty() {
                parts.push(kv);
            }
        }
    }
    parts.join("; ")
}

/// Diagnóstico booleano de uma tentativa de bootstrap (para estado/
/// doctor, mesmo quando o resultado é erro de sessão).
#[derive(Clone, Copy, Default)]
struct BootstrapDiagnostics {
    user_id_present: bool,
    login_page: bool,
}

fn bootstrap_tokens_for(
    cookie_seed: &str,
    client: &reqwest::blocking::Client,
    api_base: &str,
) -> BridgeResult<Bootstrapped> {
    bootstrap_attempt(cookie_seed, client, api_base).0
}

fn bootstrap_attempt(
    cookie_seed: &str,
    client: &reqwest::blocking::Client,
    api_base: &str,
) -> (BridgeResult<Bootstrapped>, BootstrapDiagnostics) {
    let origin = origin_of(api_base);
    let url = format!("{origin}/messages/");
    let res = client
        .get(&url)
        .header("Cookie", cookie_seed)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "text/html,application/xhtml+xml")
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Sec-Fetch-Site", "none")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Dest", "document")
        .send();
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            return (
                Err(BridgeError::bad_gateway(format!(
                    "não foi possível contactar a base do Messenger: {e}"
                ))),
                BootstrapDiagnostics::default(),
            );
        }
    };
    let status = res.status().as_u16();
    let final_url = res.url().to_string();
    let headers = res.headers().clone();
    let jar = absorb_into_jar(cookie_seed, &headers);
    let html = res.text().unwrap_or_default();
    let lsd = extract_lsd(&html);
    let fb_dtsg = extract_fb_dtsg(&html);
    let user_id = extract_user_id(&html);
    let diag = BootstrapDiagnostics {
        user_id_present: user_id.is_some(),
        login_page: bootstrap_login_page(status, &final_url, user_id.as_deref(), &html, &fb_dtsg),
    };
    // Bootstrap honesto: página de login/sem sessão (401/403, redirect
    // final para login, USER_ID:"0") é SESSION_EXPIRED mesmo quando
    // traz fb_dtsg/lsd — esses tokens numa página de login não são
    // sessão válida. diag fica registado no estado (doctor/auth).
    if diag.login_page {
        return (Err(session_expired(status)), diag);
    }
    if fb_dtsg.is_empty() {
        return (
            Err(BridgeError::bad_gateway(format!(
                "tokens GraphQL em falta — {}",
                sanitized_snippet(&html, 160)
            ))),
            diag,
        );
    }
    let jazoest = jazoest_of(&fb_dtsg);
    let mut device_id = extract_device_id(&html);
    if device_id.is_empty() {
        device_id = pseudo_uuid();
    }
    (
        Ok(Bootstrapped {
            jar_cookie: jar,
            lsd,
            fb_dtsg,
            jazoest,
            device_id,
            schema_version: extract_schema_version(&html),
            sync_params: extract_sync_params_channels(&html),
            user_id,
        }),
        diag,
    )
}

/// Probe de sessão com cookie candidato (antes de persistir): bootstrap
/// completo contra a base; base morta -> 502 "não foi possível contactar".
pub fn probe_session_with_cookie(
    candidate: &str,
    client: &reqwest::blocking::Client,
    api_base: &str,
) -> BridgeResult<Bootstrapped> {
    bootstrap_tokens_for(candidate, client, api_base)
}

fn arg_str(args: &[Value], i: usize) -> String {
    args.get(i)
        .and_then(|v| js_string(Some(v)))
        .unwrap_or_default()
}

fn arg_i64(args: &[Value], i: usize) -> i64 {
    args.get(i)
        .and_then(crate::ls::num_i64)
        .unwrap_or(0)
}

/// Cursor (db, current, next, send_sync_params, sync_channel) do bloco
/// V4/v3, se presente. Canal `None` quando o argumento está ausente/null
/// (o caller mantém o canal anterior — fallback conservador).
/// V4: 0 DatabaseID, 1 EpochID, 2 CurrentCursor, 3 NextCursor, 4 CurrentSeqID,
///     5 SyncStatus, 6 SendSyncParams, 7 MinTime..., 8 CanIgnore, 9 SyncChannel.
/// v3:  0 DatabaseID, 1 EpochID, 2 CurrentCursor, 3 NextCursor, 4 SyncStatus,
///     5 SendSyncParams, 6 MinTime..., 7 CanIgnore, 8 SyncChannel
///     (v3 sem CurrentSeqID: tudo desloca -1 a partir do índice 5).
fn extract_cursor(
    calls: &[LsCall],
    want_db: i64,
) -> Option<(i64, String, String, bool, Option<i64>)> {
    let mut fallback: Option<(i64, String, String, bool, Option<i64>)> = None;
    for call in calls {
        let is_v4 = call.name.contains("V4");
        if call.name == "LSExecuteFirstBlockForSyncTransactionV4" || !is_v4 && call.name == "LSExecuteFirstBlockForSyncTransaction" {
            let db = arg_i64(&call.args, 0);
            let current = arg_str(&call.args, 2);
            let next = arg_str(&call.args, 3);
            let flag_idx = if is_v4 { 6 } else { 5 };
            let channel_idx = if is_v4 { 9 } else { 8 };
            let send = crate::ls::truthy(call.args.get(flag_idx).unwrap_or(&Value::Null));
            let channel = call.args.get(channel_idx).and_then(crate::ls::num_i64);
            let tuple = (db, current, next, send, channel);
            if db == want_db || want_db == 0 {
                return Some(tuple);
            }
            if fallback.is_none() {
                fallback = Some(tuple);
            }
        }
    }
    fallback
}

/// Estado inicial (SendSyncParams, canal) por database, antes de
/// qualquer bloco de cursor: db1 envia a string `mailbox` quando o
/// canal foi extraído (evidência live do doctor: db1 com mailbox →
/// calls>0; sem `sync_params` → `field_exception` — o endpoint atual
/// exige o canal no preload inicial, como o browser histórico),
/// db2 envia a string `contact`. Sem string do canal disponível o
/// flag fica false e o payload omite `sync_params` (nunca inventa).
/// Outras bases: conservador.
fn sync_initial_state(db: i64, channels: &SyncParamsChannels) -> (bool, Option<i64>) {
    match db {
        1 => (
            channels.mailbox.as_deref().map(|s| !s.is_empty()).unwrap_or(false),
            Some(1),
        ),
        2 => (
            channels.contact.as_deref().map(|s| !s.is_empty()).unwrap_or(false),
            Some(2),
        ),
        _ => (false, None),
    }
}

/// Payload interno do sync GraphQL (forma da referência, sem
/// `failure_count` — esse campo é só da forma socket):
/// `{database, epoch_id: 0, last_applied_cursor, version}` mais
/// `sync_params` SÓ quando o flag SendSyncParams do canal o indica e
/// sempre como string JSON do canal; sem canal/string disponível,
/// omite-se (nunca objeto/array inteiro, nunca fallback inventado).
fn build_sync_payload(
    db: i64,
    version: i64,
    cursor: &Option<Value>,
    send_flag: bool,
    channel: Option<i64>,
    channels: &SyncParamsChannels,
) -> Value {
    let has_cursor = cursor
        .as_ref()
        .and_then(|c| c.as_str())
        .map(|s| !s.is_empty() && s != "dummy_cursor")
        .unwrap_or(false);
    let mut payload = serde_json::Map::new();
    payload.insert("database".into(), json!(db));
    payload.insert("epoch_id".into(), json!(0));
    payload.insert(
        "last_applied_cursor".into(),
        if has_cursor {
            cursor.clone().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    );
    payload.insert("version".into(), json!(version));
    if send_flag {
        if let Some(sp) = channel
            .and_then(|c| channels.for_channel(c))
            .filter(|s| !s.is_empty())
        {
            payload.insert("sync_params".into(), Value::String(sp.to_string()));
        }
    }
    Value::Object(payload)
}

/// Erro claro quando não há VersionID LS não-zero: em vez de enviar
/// `version: 0` e levar um `field_exception` opaco do servidor.
fn ls_version_not_found() -> BridgeError {
    BridgeError::bad_gateway(
        "LS_VERSION_NOT_FOUND: versão LS (VersionID) não encontrada no bootstrap — sessão validada mas extractor sem versão; corre o doctor ou reautentica",
    )
}

/// Tipos de thread LS que são grupo (`ThreadType` idx 9 da
/// referência: 2=GROUP_THREAD, 3=ROOM, 8=TINCAN_GROUP_DISAPPEARING,
/// 11=CARRIER_MESSAGING_GROUP, 16=ENCRYPTED_OVER_WA_GROUP,
/// 18/19/23/24/25=community group/broadcast, 150-155=discoverable
/// public chats, 200=XAC_GROUP).
fn thread_type_is_group(tt: i64) -> bool {
    matches!(
        tt,
        2 | 3 | 8 | 11 | 16 | 18 | 19 | 23 | 24 | 25 | 26 | 150 | 151 | 152 | 153 | 154 | 155 | 200
    )
}

/// Tipos de thread LS explicitamente 1-para-1 (referência: 1=ONE_TO_ONE,
/// 7=TINCAN_ONE_TO_ONE, 10=CARRIER_MESSAGING_ONE_TO_ONE,
/// 13=TINCAN_ONE_TO_ONE_DISAPPEARING, 15=ENCRYPTED_OVER_WA_ONE_TO_ONE).
fn thread_type_is_dm(tt: i64) -> bool {
    matches!(tt, 1 | 7 | 10 | 13 | 15)
}

/// Grupo: evidência positiva do `ThreadType` LS primeiro (grupo ou DM
/// explícitos vencem as heurísticas); sem tipo conhecido, deduz-se por
/// participantes alheios >=2, memberCount>=3 ou subtype com 'GROUP'.
pub fn is_group_thread(g: &Inner, ext: &str, t: &ThreadInfo) -> bool {
    if thread_type_is_group(t.thread_type) {
        return true;
    }
    if thread_type_is_dm(t.thread_type) {
        return false;
    }
    if t.is_group {
        return true;
    }
    if t.subtype.to_ascii_uppercase().contains("GROUP") {
        return true;
    }
    if t.member_count >= 3 {
        return true;
    }
    if let Some(parts) = g.thread_participants.get(ext) {
        let others = parts.keys().filter(|id| *id != &g.self_id).count();
        if others >= 2 {
            return true;
        }
    }
    false
}

/// Members (grupo): TODOS os participantes incluindo o próprio
/// utilizador (`isSelf: true` — o frontend encontra-o assim), com
/// `avatarUrl` do contacto quando conhecido. Se o self ainda não
/// chegou como participante (sync parcial), é sintetizado a partir de
/// `self_id`/contacto para o utilizador aparecer sempre no grupo.
/// Ordenação por nome (como antes).
pub fn compute_members(g: &Inner, ext: &str) -> Vec<Value> {
    let empty: HashMap<String, ParticipantEntry> = HashMap::new();
    let parts = g.thread_participants.get(ext).unwrap_or(&empty);
    // (id, nome, is_admin, is_self, avatar_url)
    let mut rows: Vec<(String, String, bool, bool, String)> = Vec::new();
    let mut seen_self = false;
    for (contact_id, entry) in parts {
        let is_self = !g.self_id.is_empty() && contact_id == &g.self_id;
        if is_self {
            seen_self = true;
        }
        let contact = g.contacts.get(contact_id);
        let contact_name = contact.map(|c| c.name.clone()).unwrap_or_default();
        let avatar_url = contact
            .map(|c| c.avatar_url.clone())
            .unwrap_or_default();
        let name = if !entry.nickname.is_empty() {
            entry.nickname.clone()
        } else if !contact_name.is_empty() {
            contact_name
        } else if is_self {
            "Eu".to_string()
        } else {
            contact_id.clone()
        };
        rows.push((contact_id.clone(), name, entry.is_admin, is_self, avatar_url));
    }
    if !g.self_id.is_empty() && !seen_self {
        let contact = g.contacts.get(&g.self_id);
        let contact_name = contact.map(|c| c.name.clone()).unwrap_or_default();
        let avatar_url = contact
            .map(|c| c.avatar_url.clone())
            .unwrap_or_default();
        let name = if contact_name.is_empty() {
            "Eu".to_string()
        } else {
            contact_name
        };
        rows.push((g.self_id.clone(), name, false, true, avatar_url));
    }
    rows.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    rows.into_iter()
        .map(|(id, name, is_admin, is_self, avatar_url)| {
            let mut m = serde_json::Map::new();
            m.insert("id".into(), json!(id));
            m.insert("name".into(), json!(name.clone()));
            m.insert("initials".into(), json!(initials_of(&name)));
            if is_admin {
                m.insert("role".into(), json!("admin"));
            }
            if !avatar_url.is_empty() {
                m.insert("avatarUrl".into(), json!(avatar_url));
            }
            if is_self {
                m.insert("isSelf".into(), json!(true));
            }
            Value::Object(m)
        })
        .collect()
}

fn thread_key_of(args: &[Value], i: usize) -> String {
    let v = arg_i64(args, i);
    if v != 0 {
        v.to_string()
    } else {
        arg_str(args, i).trim().to_string()
    }
}

fn recompute_unread(g: &mut Inner) {
    // Pré-calcula contagens (borrow separado de threads/messages).
    let mut counts: HashMap<String, i64> = HashMap::new();
    let watermarks: HashMap<String, i64> = g
        .threads
        .iter()
        .map(|(k, t)| (k.clone(), t.watermark))
        .collect();
    for (key, msgs) in &g.messages_by_thread {
        let wm = watermarks.get(key).copied().unwrap_or(0);
        let count = msgs
            .iter()
            .filter(|m| {
                m.get("side").and_then(|s| s.as_str()) == Some("in")
                    && m.get("ts").and_then(|v| crate::ls::num_i64(v)).unwrap_or(0) > wm
            })
            .count() as i64;
        counts.insert(key.clone(), count);
    }
    let self_id = g.self_id.clone();
    for (key, t) in g.threads.iter_mut() {
        let count = counts.get(key).copied().unwrap_or(0);
        if count > 0 {
            t.unread = count;
        } else if t.ts > t.watermark
            && !t.snippet_sender.is_empty()
            && t.snippet_sender != self_id
        {
            t.unread = t.unread.max(1);
        } else if t.ts <= t.watermark {
            t.unread = 0;
        }
    }
}

/// Desembrulha redirects `/l.php?u=<encoded>` do Facebook (mesma
/// ideia de `removeLPHP` da referência): se o path for exatamente
/// `/l.php` e houver parâmetro `u`, devolve o destino descodificado;
/// caso contrário devolve a URL intacta.
fn remove_lphp(url: &str) -> String {
    let trimmed = url.trim();
    // Path: depois de scheme://host (se houver), antes de `?`/`#`.
    let after_host = match trimmed.find("://") {
        Some(i) => match trimmed[i + 3..].find('/') {
            Some(j) => &trimmed[i + 3 + j..],
            None => return trimmed.to_string(),
        },
        None => trimmed,
    };
    let path_end = after_host
        .find(['?', '#'])
        .unwrap_or(after_host.len());
    if &after_host[..path_end] != "/l.php" {
        return trimmed.to_string();
    }
    let Some(q) = after_host.find('?') else {
        return trimmed.to_string();
    };
    let query = &after_host[q + 1..];
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "u" && !v.is_empty() {
                let decoded = percent_decode(v);
                if decoded.starts_with("http://") || decoded.starts_with("https://") {
                    return decoded;
                }
                if !decoded.is_empty() {
                    return decoded;
                }
            }
        }
    }
    trimmed.to_string()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(n) = u8::from_str_radix(hex, 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_http_url(s: &str) -> bool {
    let t = s.trim();
    t.to_ascii_lowercase().starts_with("http://") || t.to_ascii_lowercase().starts_with("https://")
}

/// Host de uma URL (`https://h/x` -> `h`); vazio sem `://`/path.
fn url_host(url: &str) -> String {
    let t = url.trim();
    let Some(i) = t.find("://") else {
        return String::new();
    };
    let rest = &t[i + 3..];
    rest.split('/').next().unwrap_or("").to_string()
}

/// Nome resolvido do autor a partir de contactos/participantes:
/// self -> contacto/nickname nesta thread ou "Eu"; outros ->
/// nickname nesta thread, depois nome do contacto. Vazio quando o
/// id é vazio ou desconhecido (o caller decide o fallback legível).
/// Núcleo sobre os mapas para poder correr durante o refresh com a
/// cache de mensagens emprestada mutavelmente.
fn resolved_author_name_core(
    contacts: &HashMap<String, crate::state::ContactInfo>,
    participants: &HashMap<String, HashMap<String, ParticipantEntry>>,
    self_id: &str,
    thread_key: &str,
    author_id: &str,
) -> String {
    if author_id.is_empty() {
        return String::new();
    }
    let nickname = participants
        .get(thread_key)
        .and_then(|parts| parts.get(author_id))
        .map(|e| e.nickname.clone())
        .unwrap_or_default();
    let contact_name = contacts
        .get(author_id)
        .map(|c| c.name.clone())
        .unwrap_or_default();
    if !self_id.is_empty() && author_id == self_id {
        if !contact_name.is_empty() {
            return contact_name;
        }
        if !nickname.is_empty() {
            return nickname;
        }
        return "Eu".to_string();
    }
    if !nickname.is_empty() {
        nickname
    } else {
        contact_name
    }
}

fn resolved_author_name(g: &Inner, thread_key: &str, author_id: &str) -> String {
    resolved_author_name_core(
        &g.contacts,
        &g.thread_participants,
        &g.self_id,
        thread_key,
        author_id,
    )
}

/// Nome do único outro participante de uma DM (fallback quando o
/// sender é desconhecido/vazio mas a thread tem só um interlocutor).
fn dm_other_name_core(
    contacts: &HashMap<String, crate::state::ContactInfo>,
    participants: &HashMap<String, HashMap<String, ParticipantEntry>>,
    self_id: &str,
    thread_key: &str,
    author_id: &str,
) -> String {
    let Some(parts) = participants.get(thread_key) else {
        return String::new();
    };
    let others: Vec<&String> = parts.keys().filter(|id| id.as_str() != self_id).collect();
    if others.len() == 1 && (author_id.is_empty() || author_id == others[0].as_str()) {
        resolved_author_name_core(
            contacts,
            participants,
            self_id,
            thread_key,
            others[0],
        )
    } else {
        String::new()
    }
}

/// Nome final do autor de uma mensagem: nunca o literal genérico
/// "Messenger" como nome de pessoa. Out -> self ou "Eu"; in ->
/// contacto/participante/outro da DM, senão "Desconhecido".
pub(crate) fn main_author_name_core(
    contacts: &HashMap<String, crate::state::ContactInfo>,
    participants: &HashMap<String, HashMap<String, ParticipantEntry>>,
    self_id: &str,
    thread_key: &str,
    author_id: &str,
    side: &str,
) -> String {
    let name = resolved_author_name_core(contacts, participants, self_id, thread_key, author_id);
    if !name.is_empty() {
        return name;
    }
    if side == "in" {
        let dm = dm_other_name_core(contacts, participants, self_id, thread_key, author_id);
        if !dm.is_empty() {
            return dm;
        }
        "Desconhecido".to_string()
    } else {
        "Eu".to_string()
    }
}

fn main_author_name(g: &Inner, thread_key: &str, author_id: &str, side: &str) -> String {
    main_author_name_core(
        &g.contacts,
        &g.thread_participants,
        &g.self_id,
        thread_key,
        author_id,
        side,
    )
}

/// Re-resolve autores nas mensagens em cache: os contactos chegam
/// frequentemente DEPOIS das mensagens no mesmo bloco de sync (ordem
/// real observada: `LSUpsertMessage` antes de
/// `LSVerifyContactRowExists`), por isso o nome congelado no insert
/// ficaria "Desconhecido"/errado para sempre. Corre no fim de cada
/// `apply_to_inner` e na leitura da cache (dispatch via
/// `fetch_thread_messages`), incluindo o autor citado em `replyTo`
/// quando há `authorId` guardado.
/// (thread, índice na cache, nome do autor, (id, nome, is_you) do citado).
type AuthorRefreshUpdate = (String, usize, String, Option<(String, String, bool)>);

pub(crate) fn refresh_cached_authors(g: &mut Inner) {
    // Cópias dos valores escalares por mensagem primeiro (sem
    // emprestar a cache enquanto se resolvem nomes).
    let mut updates: Vec<AuthorRefreshUpdate> = Vec::new();
    for (thread_key, msgs) in &g.messages_by_thread {
        for (idx, msg) in msgs.iter().enumerate() {
            let side = msg
                .get("side")
                .and_then(|v| v.as_str())
                .unwrap_or("in")
                .to_string();
            let author_id = msg
                .get("authorId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let name = main_author_name_core(
                &g.contacts,
                &g.thread_participants,
                &g.self_id,
                thread_key,
                &author_id,
                &side,
            );
            let reply = msg
                .get("replyTo")
                .and_then(|r| r.get("authorId"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|rid| {
                    let rname = resolved_author_name_core(
                        &g.contacts,
                        &g.thread_participants,
                        &g.self_id,
                        thread_key,
                        rid,
                    );
                    let rname = if rname.is_empty() {
                        if rid == g.self_id && !g.self_id.is_empty() {
                            "Eu".to_string()
                        } else {
                            "Desconhecido".to_string()
                        }
                    } else {
                        rname
                    };
                    let is_you = !g.self_id.is_empty() && rid == g.self_id;
                    (rid.to_string(), rname, is_you)
                });
            updates.push((thread_key.clone(), idx, name, reply));
        }
    }
    let self_id = g.self_id.clone();
    for (thread_key, idx, name, reply) in updates {
        let Some(msgs) = g.messages_by_thread.get_mut(&thread_key) else {
            continue;
        };
        let Some(msg) = msgs.get_mut(idx) else {
            continue;
        };
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        obj.insert("authorName".into(), json!(name));
        if let Some((rid, rname, is_you)) = reply {
            let _ = &rid;
            if let Some(reply_obj) = obj
                .get_mut("replyTo")
                .and_then(|v| v.as_object_mut())
            {
                reply_obj.insert("author".into(), json!(rname));
                if is_you && !self_id.is_empty() {
                    reply_obj.insert("authorIsYou".into(), json!(true));
                } else {
                    reply_obj.remove("authorIsYou");
                }
            }
        }
    }
}

fn set_if_nonempty(slot: &mut String, value: &str) {
    let v = value.trim();
    if !v.is_empty() {
        *slot = v.to_string();
    }
}

fn set_if_positive(slot: &mut i64, value: i64) {
    if value > 0 {
        *slot = value;
    }
}

/// Funde uma URL externa candidata (Action/Native/DefaultAction):
/// só http(s) já desembrulhado de `/l.php` entra, e só se o rascunho
/// ainda não tiver uma.
fn set_external_url(slot: &mut String, raw: &str) {
    if !slot.is_empty() {
        return;
    }
    let unwrapped = remove_lphp(raw.trim());
    if is_http_url(&unwrapped) {
        *slot = unwrapped;
    }
}

fn draft_touched_key(d: &AttachmentDraft) -> Option<String> {
    if d.thread_key.is_empty() || d.message_id.is_empty() {
        return None;
    }
    Some(format!("{}:{}", d.thread_key, d.message_id))
}

/// Encontra (ou cria) o rascunho de anexo: por `fbid` quando
/// presente (XMA/item/CTA/updates partilham o mesmo fbid), senão por
/// thread+message(+index). O índice só separa rascunhos quando ambos
/// são conhecidos e diferentes (items múltiplos do mesmo XMA).
fn draft_for<'a>(
    g: &'a mut Inner,
    fbid: &str,
    thread_key: &str,
    message_id: &str,
    index: i64,
    source: &str,
) -> &'a mut AttachmentDraft {
    let fbid = fbid.trim();
    let pos = g.pending_attachments.iter().position(|d| {
        if !fbid.is_empty() {
            if d.fbid != fbid {
                return false;
            }
            index == 0 || d.index == index || d.index == 0
        } else {
            d.fbid.is_empty()
                && d.thread_key == thread_key
                && !message_id.is_empty()
                && d.message_id == message_id
                && (index == 0 || d.index == index || d.index == 0)
        }
    });
    let pos = match pos {
        Some(p) => p,
        None => {
            g.pending_attachments.push(AttachmentDraft::default());
            g.pending_attachments.len() - 1
        }
    };
    // Teto de segurança de memória: descarta os mais antigos quando a
    // lista cresce muito (ordem de inserção; os recentes ficam).
    if g.pending_attachments.len() > 4096 {
        let excess = g.pending_attachments.len() - 4096;
        g.pending_attachments.drain(..excess);
        let last = g.pending_attachments.len() - 1;
        let target = if pos >= excess { pos - excess } else { last };
        let d = &mut g.pending_attachments[target];
        fill_draft_identity(d, fbid, thread_key, message_id, index, source);
        return d;
    }
    let d = &mut g.pending_attachments[pos];
    fill_draft_identity(d, fbid, thread_key, message_id, index, source);
    d
}

fn fill_draft_identity(
    d: &mut AttachmentDraft,
    fbid: &str,
    thread_key: &str,
    message_id: &str,
    index: i64,
    source: &str,
) {
    set_if_nonempty(&mut d.fbid, fbid);
    set_if_nonempty(&mut d.thread_key, thread_key);
    set_if_nonempty(&mut d.message_id, message_id);
    if d.index == 0 && index != 0 {
        d.index = index;
    }
    if d.source.is_empty() && !source.is_empty() {
        d.source = source.to_string();
    }
}

/// Fase A do sync: ingere TODAS as calls de anexo do bloco (ordem
/// real: a mensagem chega primeiro, os anexos logo a seguir) para os
/// rascunhos fundidos por fbid. Devolve as chaves `thread:rawMsgId`
/// tocadas, para a fase C ligar os anexos às mensagens em cache.
/// Índices `index` da referência mautrix (forma esparsa observada em
/// live); forma densa (`dsindex`) só quando o nº de args a denuncia
/// (blob >55, xma/item idem), sem tocar na heurística das mensagens.
fn ingest_attachment_call(g: &mut Inner, call: &LsCall) -> Option<String> {
    let args = &call.args;
    match call.name.as_str() {
        "LSInsertBlobAttachment" => {
            let dense = args.len() > 55;
            let (i_thread, i_type, i_mime, i_msg, i_fbid) =
                if dense { (29, 31, 32, 34, 36) } else { (27, 29, 30, 32, 34) };
            let d = draft_for(
                g,
                &arg_str(args, i_fbid),
                &thread_key_of(args, i_thread),
                &arg_str(args, i_msg),
                arg_i64(args, 23),
                "blob",
            );
            set_if_nonempty(&mut d.filename, &arg_str(args, 0));
            set_if_positive(&mut d.size_bytes, arg_i64(args, 1));
            set_if_nonempty(&mut d.playable_url, &arg_str(args, 3));
            set_if_nonempty(&mut d.playable_mime, &arg_str(args, 6));
            set_if_nonempty(&mut d.preview_url, &arg_str(args, 8));
            set_if_nonempty(&mut d.preview_mime, &arg_str(args, 11));
            set_if_positive(&mut d.width, arg_i64(args, 14));
            set_if_positive(&mut d.height, arg_i64(args, 15));
            set_if_positive(&mut d.duration_ms, arg_i64(args, 22));
            let at = arg_i64(args, i_type);
            if at != 0 {
                d.attachment_type = at;
            }
            set_if_nonempty(&mut d.mime, &arg_str(args, i_mime));
            set_if_nonempty(&mut d.title, &arg_str(args, 38));
            set_if_nonempty(&mut d.subtitle, &arg_str(args, 39));
            set_if_nonempty(&mut d.description, &arg_str(args, 40));
            set_if_nonempty(&mut d.preview_large_url, &arg_str(args, 45));
            draft_touched_key(d)
        }
        "LSInsertAttachment" => {
            let d = draft_for(
                g,
                &arg_str(args, 39),
                &thread_key_of(args, 32),
                &arg_str(args, 37),
                arg_i64(args, 26),
                "legacy",
            );
            set_if_nonempty(&mut d.filename, &arg_str(args, 1));
            set_if_positive(&mut d.size_bytes, arg_i64(args, 2));
            set_if_nonempty(&mut d.playable_url, &arg_str(args, 5));
            set_if_nonempty(&mut d.playable_mime, &arg_str(args, 8));
            set_if_nonempty(&mut d.preview_url, &arg_str(args, 10));
            set_if_nonempty(&mut d.preview_mime, &arg_str(args, 13));
            set_if_positive(&mut d.width, arg_i64(args, 16));
            set_if_positive(&mut d.height, arg_i64(args, 17));
            set_if_positive(&mut d.duration_ms, arg_i64(args, 25));
            let at = arg_i64(args, 34);
            if at != 0 {
                d.attachment_type = at;
            }
            set_if_nonempty(&mut d.mime, &arg_str(args, 35));
            set_if_nonempty(&mut d.image_url, &arg_str(args, 62));
            let action = arg_str(args, 65);
            set_external_url(&mut d.action_url, &action);
            set_if_nonempty(&mut d.title, &arg_str(args, 66));
            set_if_nonempty(&mut d.subtitle, &arg_str(args, 67));
            set_if_nonempty(&mut d.description, &arg_str(args, 70));
            set_if_nonempty(&mut d.source_text, &arg_str(args, 71));
            set_if_nonempty(&mut d.favicon_url, &arg_str(args, 72));
            set_if_nonempty(&mut d.body_text, &arg_str(args, 117));
            draft_touched_key(d)
        }
        "LSInsertStickerAttachment" => {
            let d = draft_for(
                g,
                &arg_str(args, 19),
                &thread_key_of(args, 14),
                &arg_str(args, 18),
                arg_i64(args, 12),
                "sticker",
            );
            set_if_nonempty(&mut d.playable_url, &arg_str(args, 0));
            set_if_nonempty(&mut d.playable_mime, &arg_str(args, 3));
            set_if_nonempty(&mut d.preview_url, &arg_str(args, 4));
            set_if_nonempty(&mut d.preview_mime, &arg_str(args, 7));
            set_if_positive(&mut d.width, arg_i64(args, 9));
            set_if_positive(&mut d.height, arg_i64(args, 10));
            set_if_nonempty(&mut d.mime, &arg_str(args, 11));
            set_if_nonempty(&mut d.accessibility, &arg_str(args, 13));
            set_if_nonempty(&mut d.image_url, &arg_str(args, 20));
            draft_touched_key(d)
        }
        "LSInsertXmaAttachment" => {
            let dense = args.len() > 150;
            let pick = |idx: usize, dsidx: usize| if dense { dsidx } else { idx };
            let d = draft_for(
                g,
                &arg_str(args, pick(32, 32)),
                &thread_key_of(args, pick(25, 25)),
                &arg_str(args, pick(30, 30)),
                arg_i64(args, pick(20, 20)),
                "xma",
            );
            set_if_nonempty(&mut d.filename, &arg_str(args, 1));
            set_if_positive(&mut d.size_bytes, arg_i64(args, 2));
            set_if_nonempty(&mut d.playable_url, &arg_str(args, pick(4, 4)));
            set_if_nonempty(&mut d.playable_mime, &arg_str(args, pick(7, 7)));
            set_if_nonempty(&mut d.preview_url, &arg_str(args, pick(8, 8)));
            set_if_nonempty(&mut d.preview_mime, &arg_str(args, pick(11, 11)));
            set_if_positive(&mut d.width, arg_i64(args, pick(13, 13)));
            set_if_positive(&mut d.height, arg_i64(args, pick(14, 14)));
            set_if_nonempty(&mut d.accessibility, &arg_str(args, pick(21, 21)));
            let at = arg_i64(args, pick(27, 27));
            if at != 0 {
                d.attachment_type = at;
            }
            set_if_nonempty(&mut d.image_url, &arg_str(args, pick(54, 56)));
            let action = arg_str(args, pick(57, 59));
            set_external_url(&mut d.action_url, &action);
            set_if_nonempty(&mut d.title, &arg_str(args, pick(58, 60)));
            set_if_nonempty(&mut d.subtitle, &arg_str(args, pick(59, 61)));
            set_if_nonempty(&mut d.description, &arg_str(args, pick(63, 65)));
            set_if_nonempty(&mut d.source_text, &arg_str(args, pick(64, 66)));
            set_if_nonempty(&mut d.favicon_url, &arg_str(args, pick(65, 67)));
            set_if_nonempty(&mut d.body_text, &arg_str(args, pick(115, 137)));
            set_if_nonempty(&mut d.caption_text, &arg_str(args, pick(123, 148)));
            if d.playable_url.is_empty() {
                set_if_nonempty(&mut d.playable_url, &arg_str(args, pick(126, 126)));
            }
            draft_touched_key(d)
        }
        "LSInsertAttachmentItem" => {
            let dense = args.len() > 60;
            let pick = |idx: usize, dsidx: usize| if dense { dsidx } else { idx };
            let d = draft_for(
                g,
                &arg_str(args, pick(0, 1)),
                &thread_key_of(args, pick(2, 3)),
                &arg_str(args, pick(4, 5)),
                arg_i64(args, pick(1, 2)),
                "item",
            );
            set_if_nonempty(&mut d.title, &arg_str(args, pick(8, 9)));
            set_if_nonempty(&mut d.subtitle, &arg_str(args, pick(9, 10)));
            set_if_nonempty(&mut d.playable_url, &arg_str(args, pick(13, 14)));
            set_if_nonempty(&mut d.playable_mime, &arg_str(args, pick(16, 17)));
            set_if_nonempty(&mut d.preview_url, &arg_str(args, pick(18, 19)));
            set_if_nonempty(&mut d.preview_mime, &arg_str(args, pick(21, 22)));
            set_if_positive(&mut d.width, arg_i64(args, pick(22, 23)));
            set_if_positive(&mut d.height, arg_i64(args, pick(23, 24)));
            set_if_nonempty(&mut d.image_url, &arg_str(args, pick(24, 25)));
            let action = arg_str(args, pick(30, 31));
            set_external_url(&mut d.action_url, &action);
            if d.cta_title.is_empty() {
                for i in [pick(36, 37), pick(41, 44), pick(46, 49)] {
                    let t = arg_str(args, i);
                    if !t.trim().is_empty() {
                        d.cta_title = t;
                        break;
                    }
                }
            }
            set_if_nonempty(&mut d.favicon_url, &arg_str(args, pick(49, 52)));
            set_if_nonempty(&mut d.preview_large_url, &arg_str(args, pick(52, 52)));
            draft_touched_key(d)
        }
        "LSInsertAttachmentCta" => {
            let d = draft_for(
                g,
                &arg_str(args, 1),
                &thread_key_of(args, 3),
                &arg_str(args, 5),
                arg_i64(args, 2),
                "xma",
            );
            let title = arg_str(args, 6);
            if d.title.is_empty() && !title.trim().is_empty() {
                d.title = title.clone();
            }
            set_if_nonempty(&mut d.cta_title, &title);
            let action = arg_str(args, 9);
            set_external_url(&mut d.action_url, &action);
            let native = arg_str(args, 10);
            set_external_url(&mut d.action_url, &native);
            draft_touched_key(d)
        }
        "LSUpdateExtraAttachmentColumns" => {
            let d = draft_for(
                g,
                &arg_str(args, 3),
                &thread_key_of(args, 0),
                &arg_str(args, 2),
                0,
                "",
            );
            set_if_nonempty(&mut d.preview_large_url, &arg_str(args, 21));
            set_if_positive(&mut d.width, arg_i64(args, 24));
            set_if_positive(&mut d.height, arg_i64(args, 25));
            draft_touched_key(d)
        }
        "LSUpdateAttachmentItemCtaAtIndex" => {
            let fbid = arg_str(args, 0);
            if fbid.trim().is_empty() {
                return None;
            }
            let d = draft_for(g, &fbid, "", "", arg_i64(args, 5), "");
            set_if_nonempty(&mut d.cta_title, &arg_str(args, 3));
            draft_touched_key(d)
        }
        "LSUpdateAttachmentCtaAtIndexIgnoringAuthority" => {
            let d = draft_for(
                g,
                &arg_str(args, 2),
                &thread_key_of(args, 0),
                &arg_str(args, 1),
                arg_i64(args, 6),
                "",
            );
            set_if_nonempty(&mut d.cta_title, &arg_str(args, 4));
            draft_touched_key(d)
        }
        // LSHasMatchingAttachmentCTA / LSGetFirstAvailableAttachmentCTAID:
        // só consultas do cliente LS, sem dados novos para fundir.
        _ => None,
    }
}

fn draft_external_url(d: &AttachmentDraft) -> String {
    let u = remove_lphp(&d.action_url);
    if is_http_url(&u) {
        u
    } else {
        String::new()
    }
}

/// Publicação/link (pedido do utilizador): XMA, item de anexo, CTA,
/// legacy com URL externa/ActionUrl, ou qualquer draft com
/// `AttachmentType` 7 (XMA) — mesmo que traga preview/playable de
/// vídeo/foto. Publicações NUNCA viram `Attachment` (sem cartão em
/// Files, sem download/preview do vídeo da publicação); o conteúdo
/// visível é só a URL externa em texto. Blob/sticker/legacy de média
/// direta não são publicações e mantêm-se como attachments.
fn is_publication_draft(d: &AttachmentDraft, external: &str) -> bool {
    d.source == "xma"
        || d.source == "item"
        || d.attachment_type == 7
        || !external.is_empty()
}

/// URLs externas (já desembrulhadas) de todos os rascunhos, sem
/// duplicados e por ordem de aparecimento.
fn external_urls_of(drafts: &[AttachmentDraft]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in drafts {
        let u = draft_external_url(d);
        if !u.is_empty() && !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

/// Acrescenta ao texto do remetente os URLs externos que ainda lá
/// não estão (um por linha); nunca altera texto que já os contém.
fn append_missing_urls(text: &str, urls: &[String]) -> String {
    let mut t = text.to_string();
    for u in urls {
        if !t.contains(u.as_str()) {
            if !t.is_empty() {
                t.push('\n');
            }
            t.push_str(u);
        }
    }
    t
}

/// (url, mime) do conteúdo multimédia do rascunho: playable primeiro,
/// depois preview grande/preview/imagem (mesma ordem da referência).
fn draft_media_url(d: &AttachmentDraft) -> (String, String) {
    let candidates = [
        (&d.playable_url, &d.playable_mime),
        (&d.preview_large_url, &d.preview_mime),
        (&d.preview_url, &d.preview_mime),
        (&d.image_url, &d.mime),
    ];
    for (url, mime) in candidates {
        if !url.trim().is_empty() {
            return (url.trim().to_string(), mime.trim().to_string());
        }
    }
    (String::new(), String::new())
}

fn kind_for_draft(d: &AttachmentDraft, mime: &str) -> &'static str {
    if d.source == "sticker" || d.attachment_type == 1 {
        return "sticker";
    }
    if mime.starts_with("image/") {
        return "image";
    }
    if mime.starts_with("video/") {
        return "video";
    }
    if mime.starts_with("audio/") {
        return "audio";
    }
    match d.attachment_type {
        2 | 3 | 8 => "image",
        4 | 9 => "video",
        5 | 11 => "audio",
        _ => "file",
    }
}

fn draft_name(d: &AttachmentDraft, url: &str, kind: &str) -> String {
    for cand in [
        &d.filename,
        &d.title,
        &d.subtitle,
        &d.cta_title,
        &d.accessibility,
    ] {
        if !cand.trim().is_empty() {
            return cand.trim().to_string();
        }
    }
    for cand in [&d.description, &d.body_text, &d.caption_text, &d.source_text] {
        if !cand.trim().is_empty() {
            return truncate_chars(cand.trim(), 160);
        }
    }
    let host = url_host(url);
    if !host.is_empty() {
        return host;
    }
    match kind {
        "image" => "Imagem".to_string(),
        "video" => "Vídeo".to_string(),
        "audio" => "Áudio".to_string(),
        "sticker" => "Sticker".to_string(),
        _ => {
            if !draft_external_url(d).is_empty() {
                "Link".to_string()
            } else {
                "Ficheiro".to_string()
            }
        }
    }
}

fn attachment_input(
    d: &AttachmentDraft,
    url: &str,
    kind: &str,
    mime: &str,
    meta: Option<String>,
) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("name".into(), json!(draft_name(d, url, kind)));
    if let Some(meta) = meta.filter(|s| !s.trim().is_empty()) {
        m.insert("meta".into(), json!(meta));
    }
    if !kind.is_empty() {
        m.insert("kind".into(), json!(kind));
    }
    if !mime.is_empty() {
        m.insert("mimeType".into(), json!(mime));
    }
    if d.size_bytes > 0 {
        m.insert("sizeBytes".into(), json!(d.size_bytes));
    }
    if d.duration_ms > 0 {
        m.insert("durationMs".into(), json!(d.duration_ms));
    }
    if d.width > 0 {
        m.insert("width".into(), json!(d.width));
    }
    if d.height > 0 {
        m.insert("height".into(), json!(d.height));
    }
    if !url.is_empty() {
        m.insert("url".into(), json!(url));
    }
    Value::Object(m)
}

/// Converte um rascunho fundido nos attachments (valores de entrada
/// para `normalize_attachment`) do formato do frontend.
///
/// Publicações/links/XMA (`is_publication_draft`) NUNCA geram
/// attachment: nem o link como ficheiro, nem a preview, nem o
/// playable de vídeo/foto associado à publicação (sem entrada em
/// Files, sem cartão, sem botão de download — pedido explícito do
/// utilizador). O único conteúdo visível é a URL externa no texto
/// (`draft_visible_lines`).
///
/// Blob/sticker/legacy de média direta: playable senão preview, com
/// mime, dimensões, tamanho/duração quando conhecidos. Sem URL nem
/// texto útil, devolve lista vazia (o placeholder "[anexo]" só
/// aparece quando literalmente nada existe).
fn draft_to_attachments(d: &AttachmentDraft) -> Vec<Value> {
    let external = draft_external_url(d);
    if is_publication_draft(d, &external) {
        return Vec::new();
    }
    let (media_url, media_mime) = draft_media_url(d);
    let has_textual = !d.title.trim().is_empty()
        || !d.description.trim().is_empty()
        || !d.body_text.trim().is_empty()
        || !d.caption_text.trim().is_empty()
        || !d.subtitle.trim().is_empty();
    if external.is_empty() && media_url.is_empty() && !has_textual {
        return Vec::new();
    }
    let mut out = Vec::new();
    if !media_url.is_empty() {
        let mime = if !media_mime.is_empty() {
            media_mime
        } else {
            d.mime.clone()
        };
        let kind = kind_for_draft(d, &mime);
        out.push(attachment_input(d, &media_url, kind, &mime, None));
        return out;
    }
    // Só texto (legacy de média direta sem URL):
    // cartão com o nome/meta textuais; o texto visível vai na
    // mensagem (draft_visible_lines).
    let kind = kind_for_draft(d, &d.mime);
    out.push(attachment_input(d, "", kind, &d.mime, None));
    out
}

/// Linhas de texto visível derivadas de um anexo, para mensagens sem
/// texto próprio. Publicações/links/XMA: SÓ a URL externa
/// desembrulhada — nunca título/subtítulo/descrição/source/favicon
/// nem o nome da conta dona da publicação. Média direta:
/// título/descrição quando existem.
fn draft_visible_lines(d: &AttachmentDraft) -> Vec<String> {
    let external = draft_external_url(d);
    if is_publication_draft(d, &external) {
        if !external.is_empty() {
            return vec![external];
        }
        // Sem URL externa: nunca o título da publicação. Único
        // fallback textual admissível: corpo/descrição de uma
        // publicação legacy sem qualquer media associada (posts
        // antigos via LSInsertAttachment só com descrição), para
        // não regredir essas mensagens para "[anexo]" — e mesmo
        // essas já não geram cartão/attachment.
        if d.source == "legacy" && draft_media_url(d).0.is_empty() {
            for cand in [&d.description, &d.body_text, &d.caption_text] {
                let t = cand.trim();
                if !t.is_empty() {
                    return vec![t.to_string()];
                }
            }
        }
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let push = |lines: &mut Vec<String>, s: &str| {
        let t = s.trim();
        if !t.is_empty() && !lines.iter().any(|l| l == t) {
            lines.push(t.to_string());
        }
    };
    for cand in [&d.title, &d.description, &d.body_text, &d.caption_text] {
        push(&mut lines, cand);
    }
    if lines.is_empty() {
        push(&mut lines, &d.subtitle);
    }
    if lines.is_empty() {
        push(&mut lines, &d.accessibility);
    }
    if lines.is_empty() {
        push(&mut lines, &d.filename);
    }
    lines
}

fn attachments_visible_lines(drafts: &[AttachmentDraft]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in drafts {
        for line in draft_visible_lines(d) {
            if !out.contains(&line) {
                out.push(line);
            }
        }
    }
    out
}

/// Fase C: liga os rascunhos tocados neste bloco às mensagens já em
/// cache (anexos que chegaram depois da mensagem, ou em blocos
/// posteriores), preenchendo `attachments` e o texto quando a
/// mensagem tinha só o placeholder "[anexo]"/vazio.
fn apply_drafts_to_cached(g: &mut Inner, touched: &[String]) {
    for key in touched {
        let Some((thread, raw)) = key.split_once(':') else {
            continue;
        };
        let drafts: Vec<AttachmentDraft> = g
            .pending_attachments
            .iter()
            .filter(|d| d.thread_key == thread && d.message_id == raw)
            .cloned()
            .collect();
        if drafts.is_empty() {
            continue;
        }
        let normalized: Vec<Value> = drafts
            .iter()
            .flat_map(draft_to_attachments)
            .filter_map(|a| normalize_attachment(&a))
            .collect();
        let lines = attachments_visible_lines(&drafts);
        let derived_text = if lines.is_empty() {
            String::new()
        } else {
            truncate_chars(&lines.join("\n"), 4000)
        };
        let external_urls = external_urls_of(&drafts);
        // (ts, texto novo, texto antigo) para a preview da thread.
        let mut preview_patch: Option<(i64, String, String)> = None;
        if let Some(msgs) = g.messages_by_thread.get_mut(thread) {
            let wanted_id = format!("{thread}:{raw}");
            let suffix = format!(":{raw}");
            for msg in msgs.iter_mut() {
                let Some(id) = msg.get("id").and_then(|v| v.as_str()) else {
                    continue;
                };
                if id != wanted_id && !id.ends_with(&suffix) {
                    continue;
                }
                let old_text = msg
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(obj) = msg.as_object_mut() {
                    if !normalized.is_empty() {
                        obj.insert("attachments".into(), json!(normalized.clone()));
                    } else {
                        // Publicações/links nunca deixam cartão para
                        // trás: sem attachments convertíveis, a chave
                        // sai (ex.: updates de CTA tardios).
                        obj.remove("attachments");
                    }
                    if (old_text.is_empty() || old_text == "[anexo]") && !derived_text.is_empty()
                    {
                        obj.insert("text".into(), json!(derived_text.clone()));
                        let ts = msg.get("ts").and_then(crate::ls::num_i64).unwrap_or(0);
                        preview_patch = Some((ts, derived_text.clone(), old_text.clone()));
                    } else if !old_text.is_empty() && old_text != "[anexo]" {
                        // Texto do remetente mantém-se; só se lhe
                        // acrescentam os URLs externos em falta.
                        let new_text = append_missing_urls(&old_text, &external_urls);
                        if new_text != old_text {
                            obj.insert("text".into(), json!(new_text.clone()));
                            let ts = msg.get("ts").and_then(crate::ls::num_i64).unwrap_or(0);
                            preview_patch = Some((ts, new_text, old_text.clone()));
                        }
                    }
                }
            }
        }
        if let Some((ts, new_text, old_text)) = preview_patch {
            if let Some(t) = g.threads.get_mut(thread) {
                if t.ts == ts
                    && (t.preview.is_empty()
                        || t.preview == "[anexo]"
                        || t.preview == old_text
                        || t.preview == derived_text)
                {
                    t.preview = new_text;
                }
            }
        }
    }
}

/// Aplica chamadas LS ao estado interno; devolve mensagens fresh
/// (para broadcast, quando first_sync_done já era true).
fn apply_to_inner(g: &mut Inner, calls: &[LsCall]) -> Vec<Value> {
    // Fase A: funde todas as calls de anexo do bloco em rascunhos
    // (a mensagem chega antes dos anexos no bloco real; sem esta
    // fase os anexos seriam perdidos ou chegariam tarde demais).
    let mut touched_attachments: Vec<String> = Vec::new();
    for call in calls {
        if let Some(key) = ingest_attachment_call(g, call) {
            if !touched_attachments.contains(&key) {
                touched_attachments.push(key);
            }
        }
    }
    let mut fresh: Vec<Value> = Vec::new();
    for call in calls {
        let args = &call.args;
        match call.name.as_str() {
            "LSDeleteThenInsertThread" | "LSUpdateOrInsertThread" => {
                let key = thread_key_of(args, 7);
                if key.is_empty() || key == "0" {
                    continue;
                }
                // Heurística index-vs-dense(dsindex): args densas (>120)
                // de chamadas numéricas seguem a assinatura dsindex.
                let dense = args.len() > 120;
                let pick = |idx: usize, dsidx: usize| -> usize {
                    if dense {
                        dsidx
                    } else {
                        idx
                    }
                };
                let entry = g.threads.entry(key.clone()).or_default();
                let ts = arg_i64(args, 0);
                if ts > 0 {
                    entry.ts = ts;
                }
                if let Some(wm) = args.get(1).and_then(crate::ls::num_i64) {
                    entry.watermark = wm;
                }
                let preview = arg_str(args, 2);
                if !preview.is_empty() {
                    entry.preview = preview;
                }
                let title = arg_str(args, 3);
                if !title.is_empty() {
                    entry.title = title;
                }
                let avatar = arg_str(args, 4);
                if !avatar.is_empty() {
                    entry.avatar_url = Some(avatar);
                }
                let sender = arg_i64(args, pick(18, 22));
                if sender != 0 {
                    entry.snippet_sender = sender.to_string();
                }
                if call.name == "LSDeleteThenInsertThread" {
                    // ThreadType (idx 9 nas duas formas da referência):
                    // evidência positiva de grupo/DM.
                    let tt = arg_i64(args, 9);
                    if tt != 0 {
                        entry.thread_type = tt;
                        if thread_type_is_group(tt) {
                            entry.is_group = true;
                        } else if thread_type_is_dm(tt) {
                            entry.is_group = false;
                        }
                    }
                    let avatar_fallback = arg_str(args, 11);
                    if !avatar_fallback.is_empty() && entry.avatar_url.is_none() {
                        entry.avatar_url = Some(avatar_fallback);
                    }
                    let mc = arg_i64(args, pick(77, 112));
                    if mc != 0 {
                        entry.member_count = mc;
                    }
                    let st = arg_i64(args, pick(85, 136));
                    if st != 0 {
                        entry.subtype = st.to_string();
                    }
                    if let Some(u) = args.get(pick(89, 152)).and_then(crate::ls::num_i64) {
                        entry.unread = u;
                    }
                } else {
                    let st = arg_i64(args, 106);
                    if st != 0 {
                        entry.subtype = st.to_string();
                    }
                }
                if !thread_type_is_dm(entry.thread_type)
                    && (entry.member_count >= 3
                        || entry.subtype.to_ascii_uppercase().contains("GROUP"))
                {
                    entry.is_group = true;
                }
            }
            "LSUpdateThreadSnippet" => {
                let key = thread_key_of(args, 0);
                if key.is_empty() || key == "0" {
                    continue;
                }
                let entry = g.threads.entry(key).or_default();
                let snippet = arg_str(args, 1);
                if !snippet.is_empty() {
                    entry.preview = snippet;
                }
                let sender = arg_i64(args, 3);
                if sender != 0 {
                    entry.snippet_sender = sender.to_string();
                }
            }
            "LSMarkThreadRead" => {
                // {0 watermark, 1 threadKey} — ordem trocada!
                let key = thread_key_of(args, 1);
                let wm = arg_i64(args, 0);
                if let Some(t) = g.threads.get_mut(&key) {
                    t.watermark = t.watermark.max(wm);
                    t.unread = 0;
                }
            }
            "LSMarkThreadReadV2" => {
                let key = thread_key_of(args, 0);
                let wm = arg_i64(args, 1);
                if let Some(t) = g.threads.get_mut(&key) {
                    t.watermark = t.watermark.max(wm);
                    t.unread = 0;
                }
            }
            "LSUpdateReadReceipt" => {
                // {0 watermark, 1 threadKey, 2 contactId, 3 readActionTs}
                let key = thread_key_of(args, 1);
                let wm = arg_i64(args, 0);
                let contact = arg_i64(args, 2);
                let self_id = g.self_id.clone();
                if !self_id.is_empty() && contact.to_string() == self_id {
                    if let Some(t) = g.threads.get_mut(&key) {
                        t.watermark = t.watermark.max(wm);
                        t.unread = 0;
                    }
                }
            }
            "LSSyncUpdateThreadName" => {
                // {0 threadName, 1 threadKey}
                let key = thread_key_of(args, 1);
                let name = arg_str(args, 0);
                if let Some(t) = g.threads.get_mut(&key) {
                    if !name.is_empty() {
                        t.title = name;
                    }
                }
            }
            "LSDeleteThread" => {
                let key = thread_key_of(args, 0);
                g.threads.remove(&key);
                g.messages_by_thread.remove(&key);
                g.thread_participants.remove(&key);
                g.thread_ranges.remove(&key);
                g.fetched_latest_at.remove(&key);
                g.older_exhausted.remove(&key);
                g.pending_attachments.retain(|d| d.thread_key != key);
            }
            "LSDeleteThenInsertContact" => {
                let id = thread_key_of(args, 0);
                if id.is_empty() || id == "0" {
                    continue;
                }
                let pic = arg_str(args, 2);
                let large = arg_str(args, 5);
                let name = arg_str(args, 9);
                let entry = g.contacts.entry(id).or_default();
                if !name.is_empty() {
                    entry.name = name;
                }
                let avatar = if !large.is_empty() { large } else { pic };
                if !avatar.is_empty() {
                    entry.avatar_url = avatar;
                }
            }
            "LSVerifyContactRowExists" => {
                let id = thread_key_of(args, 0);
                if id.is_empty() || id == "0" {
                    continue;
                }
                let is_self = args
                    .get(13)
                    .map(crate::ls::truthy)
                    .unwrap_or(false);
                if is_self {
                    g.self_id = id.clone();
                }
                let pic = arg_str(args, 2);
                let name = arg_str(args, 3);
                if !name.is_empty() || !pic.is_empty() {
                    let entry = g.contacts.entry(id).or_default();
                    if !name.is_empty() {
                        entry.name = name;
                    }
                    if !pic.is_empty() {
                        entry.avatar_url = pic;
                    }
                }
            }
            "LSAddParticipantIdToGroupThread" => {
                let key = thread_key_of(args, 0);
                let contact = arg_i64(args, 1);
                if key.is_empty() || contact == 0 {
                    continue;
                }
                g.thread_participants
                    .entry(key)
                    .or_default()
                    .insert(
                        contact.to_string(),
                        ParticipantEntry {
                            is_admin: args
                                .get(6)
                                .map(crate::ls::truthy)
                                .unwrap_or(false),
                            nickname: arg_str(args, 5),
                            watermark: arg_i64(args, 2),
                        },
                    );
            }
            "LSRemoveParticipantFromThread" => {
                let key = thread_key_of(args, 0);
                let contact = arg_i64(args, 1);
                if let Some(parts) = g.thread_participants.get_mut(&key) {
                    parts.remove(&contact.to_string());
                }
            }
            "LSUpdateThreadParticipantAdminStatus" => {
                let key = thread_key_of(args, 0);
                let contact = arg_i64(args, 1);
                let is_admin = args.get(2).map(crate::ls::truthy).unwrap_or(false);
                if let Some(entry) = g
                    .thread_participants
                    .get_mut(&key)
                    .and_then(|p| p.get_mut(&contact.to_string()))
                {
                    entry.is_admin = is_admin;
                }
            }
            "LSInsertMessage" | "LSDeleteThenInsertMessage" | "LSUpsertMessage" => {
                if let Some(m) = apply_message(g, args) {
                    fresh.push(m);
                }
            }
            "LSExecuteFirstBlockForSyncTransactionV4"
            | "LSExecuteFirstBlockForSyncTransaction" => {
                let is_v4 = call.name.contains("V4");
                let db = arg_i64(args, 0);
                let next = arg_str(args, 3);
                if !next.is_empty() && next != "dummy_cursor" && db != 0 {
                    g.cursors.insert(db, json!(next));
                }
                let flag_idx = if is_v4 { 6 } else { 5 };
                let channel_idx = if is_v4 { 9 } else { 8 };
                let send = args.get(flag_idx).map(crate::ls::truthy).unwrap_or(false);
                if db != 0 {
                    g.send_sync_params.insert(db, send);
                    // Canal ausente/null mantém o anterior (fallback
                    // conservador); canal 0 (e2ee) é valor válido.
                    if let Some(channel) =
                        args.get(channel_idx).and_then(crate::ls::num_i64)
                    {
                        g.sync_channel.insert(db, channel);
                    }
                }
            }
            "LSInsertNewMessageRange" => {
                // {0 thread, 1 minTemplate, 2 maxTemplate, 3 minMsgId,
                //  4 maxMsgId, 5 minTs, 6 maxTs, 7 hasMoreBefore, 8 hasMoreAfter}
                let key = thread_key_of(args, 0);
                if key.is_empty() || key == "0" {
                    continue;
                }
                let has_before = args
                    .get(7)
                    .filter(|v| !v.is_null())
                    .map(crate::ls::truthy);
                let has_after = args
                    .get(8)
                    .filter(|v| !v.is_null())
                    .map(crate::ls::truthy);
                let entry = g.thread_ranges.entry(key).or_default();
                if let Some(v) = args.get(5).and_then(crate::ls::num_i64) {
                    entry.min_ts = v;
                }
                if let Some(v) = args.get(6).and_then(crate::ls::num_i64) {
                    entry.max_ts = v;
                }
                let min_id = arg_str(args, 3);
                if !min_id.is_empty() {
                    entry.min_id = min_id;
                }
                let max_id = arg_str(args, 4);
                if !max_id.is_empty() {
                    entry.max_id = max_id;
                }
                if let Some(b) = has_before {
                    entry.has_more_before = Some(b);
                }
                if let Some(b) = has_after {
                    entry.has_more_after = Some(b);
                }
            }
            "LSUpdateExistingMessageRange" => {
                // {0 thread, 1 ts, 2 bool2, 3 bool3}: bool2 && !bool3
                // limpa hasMoreBefore; senão limpa hasMoreAfter.
                let key = thread_key_of(args, 0);
                if key.is_empty() || key == "0" {
                    continue;
                }
                let ts = arg_i64(args, 1);
                let b2 = args.get(2).map(crate::ls::truthy).unwrap_or(false);
                let b3 = args.get(3).map(crate::ls::truthy).unwrap_or(false);
                let entry = g.thread_ranges.entry(key).or_default();
                if b2 && !b3 {
                    entry.has_more_before = Some(false);
                    if ts > 0 {
                        entry.min_ts = ts;
                    }
                } else {
                    entry.has_more_after = Some(false);
                }
            }
            "LSDeleteExistingMessageRanges" => {
                let key = thread_key_of(args, 0);
                g.thread_ranges.remove(&key);
            }
            _ => {}
        }
    }
    // Fase C: liga anexos tocados às mensagens em cache (incluindo
    // as que chegaram antes dos anexos e as de blocos anteriores).
    apply_drafts_to_cached(g, &touched_attachments);
    // Autores podem ter chegado depois das mensagens neste bloco.
    refresh_cached_authors(g);
    recompute_unread(g);
    // As cópias fresh (broadcast) foram construídas no insert, com
    // autor/anexos possivelmente incompletos: substitui-as pelas
    // versões já reconciliadas da cache.
    if !fresh.is_empty() {
        let mut by_id: HashMap<String, Value> = HashMap::new();
        for msgs in g.messages_by_thread.values() {
            for m in msgs {
                if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                    by_id.insert(id.to_string(), m.clone());
                }
            }
        }
        for f in fresh.iter_mut() {
            if let Some(id) = f.get("id").and_then(|v| v.as_str()) {
                if let Some(updated) = by_id.get(id) {
                    *f = updated.clone();
                }
            }
        }
    }
    fresh
}

fn apply_message(g: &mut Inner, args: &[Value]) -> Option<Value> {
    let dense = args.len() > 100;
    let p = |idx: usize, dsidx: usize| if dense { dsidx } else { idx };
    let thread_key = thread_key_of(args, 3);
    if thread_key.is_empty() || thread_key == "0" {
        return None;
    }
    let text_raw = arg_str(args, 0);
    let ts = arg_i64(args, 5);
    let message_id = arg_str(args, 8);
    let offline = arg_str(args, 9);
    let sender = arg_i64(args, 10);
    let sender_str = if sender != 0 {
        sender.to_string()
    } else {
        String::new()
    };
    let is_admin = args
        .get(p(12, 13))
        .map(crate::ls::truthy)
        .unwrap_or(false);
    let reply_source = arg_str(args, p(23, 28));
    let reply_snippet = arg_str(args, p(27, 32));
    let reply_text = arg_str(args, p(28, 33));
    let reply_to_user = arg_i64(args, p(29, 34));
    let reply_media_url = arg_str(args, p(31, 37));

    let self_id = g.self_id.clone();
    let is_out = !sender_str.is_empty() && sender_str == self_id;
    let side = if is_out { "out" } else { "in" };

    // Anexos já fundidos na fase A deste bloco (por thread+message).
    let drafts: Vec<AttachmentDraft> = g
        .pending_attachments
        .iter()
        .filter(|d| {
            d.thread_key == thread_key
                && ((!message_id.is_empty() && d.message_id == message_id)
                    || (!offline.is_empty() && d.message_id == offline))
        })
        .cloned()
        .collect();

    let text = if !text_raw.is_empty() {
        // Texto do remetente fica intacto; publicações anexas só lhe
        // acrescentam a URL externa (nunca título/nome da conta).
        append_missing_urls(&text_raw, &external_urls_of(&drafts))
    } else if is_admin {
        return None;
    } else {
        // Sem texto próprio: o conteúdo visível vem dos anexos
        // (só a URL nas publicações/links; título/descrição na média
        // direta). O placeholder "[anexo]" só fica quando não há
        // literalmente nada para mostrar.
        let lines = attachments_visible_lines(&drafts);
        if !lines.is_empty() {
            truncate_chars(&lines.join("\n"), 4000)
        } else if reply_media_url.starts_with("http") {
            reply_media_url.clone()
        } else {
            "[anexo]".to_string()
        }
    };

    let id = if !message_id.is_empty() {
        format!("{thread_key}:{message_id}")
    } else if !offline.is_empty() {
        if is_out {
            format!("{thread_key}:out-{offline}")
        } else {
            format!("{thread_key}:{offline}")
        }
    } else {
        format!("{thread_key}:{ts}-{sender_str}")
    };

    // Nome resolvido já (contactos podem chegar mais tarde — o
    // refresh no fim do bloco corrige); nunca o genérico "Messenger".
    let author_name = main_author_name(g, &thread_key, &sender_str, side);

    let reply_to = if !reply_source.is_empty() {
        let reply_author_id = reply_to_user.to_string();
        let mut m = serde_json::Map::new();
        m.insert("id".into(), json!(format!("{thread_key}:{reply_source}")));
        if reply_to_user != 0 {
            m.insert("authorId".into(), json!(reply_author_id.clone()));
        }
        let reply_author = if reply_to_user != 0 {
            let n = resolved_author_name(g, &thread_key, &reply_author_id);
            if n.is_empty() {
                if reply_author_id == self_id && !self_id.is_empty() {
                    "Eu".to_string()
                } else {
                    "Desconhecido".to_string()
                }
            } else {
                n
            }
        } else {
            String::new()
        };
        m.insert("author".into(), json!(reply_author));
        let rtext = if !reply_text.is_empty() {
            reply_text.clone()
        } else if !reply_snippet.is_empty() {
            reply_snippet.clone()
        } else {
            reply_media_url.clone()
        };
        m.insert("text".into(), json!(rtext));
        if !self_id.is_empty() && reply_author_id == self_id {
            m.insert("authorIsYou".into(), json!(true));
        }
        Some(Value::Object(m))
    } else {
        None
    };

    let attachments_input: Vec<Value> =
        drafts.iter().flat_map(draft_to_attachments).collect();
    let status = if is_out { "delivered" } else { "received" };
    let built = build_message(&MessageInput {
        id: id.clone(),
        conversation_id: format!("com.strawberry.messenger:{thread_key}"),
        side: side.to_string(),
        author_name,
        author_id: sender_str.clone(),
        text: text.clone(),
        ts,
        status: status.to_string(),
        reply_to,
        attachments: if attachments_input.is_empty() {
            None
        } else {
            Some(attachments_input)
        },
    });

    let list = g.messages_by_thread.entry(thread_key.clone()).or_default();
    if list
        .iter()
        .any(|m| m.get("id").and_then(|i| i.as_str()) == Some(id.as_str()))
    {
        return None; // dedup: já está na cache, não é fresh
    }
    list.push(built.clone());
    list.sort_by_key(|m| m.get("ts").and_then(crate::ls::num_i64).unwrap_or(0));
    let excess = list.len().saturating_sub(MAX_CACHED_MESSAGES);
    if excess > 0 {
        list.drain(..excess);
    }

    let entry = g.threads.entry(thread_key).or_default();
    if ts >= entry.ts {
        entry.ts = ts;
        if !text.is_empty() {
            entry.preview = text;
        }
    }
    if is_out && !self_id.is_empty() {
        entry.snippet_sender = self_id;
    }
    Some(built)
}

/// `epoch_id` das tasks (referência `taskManager`): número
/// `(ms<<22)|rand22`, nunca string de nanossegundos.
fn task_epoch_id(now_ms: i64, entropy: u64) -> u64 {
    offline_candidate(now_ms, entropy)
}

/// Batch de tasks type 3 (referência `socket.TaskPayload`):
/// `epoch_id` número, `version_id` string do VersionID real e
/// `data_trace_id` omitido quando vazio (omitempty na referência).
fn build_task_batch(
    tasks: &[(String, String, Value)],
    version_id: &str,
    epoch_id: u64,
    first_task_id: u64,
) -> Value {
    let task_objs: Vec<Value> = tasks
        .iter()
        .enumerate()
        .map(|(i, (label, queue, payload))| {
            json!({
                "label": label,
                "payload": serde_json::to_string(payload).unwrap_or_else(|_| "{}".into()),
                "queue_name": queue,
                "task_id": first_task_id + i as u64,
                "failure_count": null,
            })
        })
        .collect();
    json!({
        "epoch_id": epoch_id,
        "version_id": version_id,
        "tasks": task_objs,
    })
}

/// Payload da FetchMessagesTask 228 (referência `socket/threads.go`):
/// `direction: 0`, âncora por timestamp/id e cursor db1 corrente —
/// nunca cursor vazio quando já houve sync.
fn build_fetch_messages_payload(
    thread_key: i64,
    reference_timestamp_ms: i64,
    reference_message_id: &str,
    cursor: &str,
) -> Value {
    json!({
        "thread_key": thread_key,
        "direction": 0,
        "reference_timestamp_ms": reference_timestamp_ms,
        "reference_message_id": reference_message_id,
        "sync_group": 1,
        "cursor": cursor,
    })
}

/// Payload da FetchThreadsTask 145 (referência `socket/database.go`):
/// `messaging_tag` presente como `null` (sem omitempty lá).
fn build_fetch_threads_payload(cursor: Value) -> Value {
    json!({
        "is_after": 0,
        "parent_thread_key": -1,
        "reference_thread_key": 0,
        "reference_activity_timestamp": 9999999999999i64,
        "additional_pages_to_fetch": 0,
        "cursor": cursor,
        "messaging_tag": Value::Null,
        "sync_group": 1,
    })
}

/// Payload da SendMessageTask 46 (referência dos enums):
/// source 65537 (MESSENGER_INBOX_IN_THREAD), initiating_source 1,
/// `otid` como string, reply `reply_type: 0`; `attachment_fbids`
/// omitido quando vazio (omitempty na referência).
fn build_send_payload(
    thread_key: i64,
    otid: &str,
    text: &str,
    reply_source: Option<String>,
) -> Value {
    let mut payload = json!({
        "thread_id": thread_key,
        "otid": otid,
        "source": 65537,
        "initiating_source": 1,
        "send_type": 1,
        "sync_group": 1,
        "skip_url_preview_gen": 0,
        "text_has_links": if text.contains("http://") || text.contains("https://") { 1 } else { 0 },
        "multitab_env": 0,
        "text": text,
    });
    if let Some(src) = reply_source.filter(|s| !s.is_empty()) {
        payload["reply_metadata"] = json!({
            "reply_source_id": src,
            "reply_source_type": 1,
            "reply_type": 0,
        });
    }
    payload
}

/// Precisa de (mais) uma busca das mensagens mais recentes?
/// Sim quando a cache está vazia (sem tentativa ainda), quando a
/// última atividade conhecida da thread é mais nova do que a
/// mensagem mais nova em cache — o caso do snapshot antigo do sync
/// de inbox — ou quando a janela tem placeholders "[anexo]" que um
/// fetch ancorado pode completar com os anexos. Tentativa já feita
/// para este `thread_ts` não repete.
fn latest_fetch_needed(
    cached_max_ts: i64,
    thread_ts: i64,
    attempted: Option<i64>,
    has_placeholder: bool,
) -> bool {
    if thread_ts > 0 {
        (cached_max_ts < thread_ts || has_placeholder) && attempted != Some(thread_ts)
    } else {
        cached_max_ts == 0 && attempted.is_none()
    }
}

/// Id cru do provider a partir do nosso id de cache
/// `"{thread}:{raw}"` (thread keys LS são numéricos, sem `:`).
fn raw_message_id(full_id: &str, ext: &str) -> String {
    if let Some(rest) = full_id.strip_prefix(ext).and_then(|s| s.strip_prefix(':')) {
        return rest.to_string();
    }
    match full_id.split_once(':') {
        Some((_, rest)) => rest.to_string(),
        None => full_id.to_string(),
    }
}

impl App {
    pub fn origin(&self) -> String {
        origin_of(&self.config.api_base)
    }

    /// Jar em memória: semente = cookie colado, depois absorve Set-Cookie.
    fn cookie_jar(&self) -> String {
        let mut g = self.inner.lock().unwrap();
        if g.jar_cookie.is_empty() {
            g.jar_cookie = g.cookie.trim().to_string();
        }
        g.jar_cookie.clone()
    }

    fn absorb_response(&self, headers: &reqwest::header::HeaderMap) {
        let mut g = self.inner.lock().unwrap();
        let jar = g.jar_cookie.clone();
        g.jar_cookie = absorb_into_jar(&jar, headers);
    }

    /// Limpa jar/tokens/cursores LS (cookie novo ou logout).
    pub fn reset_gql_session(&self) {
        let mut g = self.inner.lock().unwrap();
        g.jar_cookie = String::new();
        g.lsd = String::new();
        g.fb_dtsg = String::new();
        g.jazoest = String::new();
        g.req_counter = 0;
        g.device_id = String::new();
        g.schema_version = None;
        g.sync_params = SyncParamsChannels::default();
        g.cursors.clear();
        g.send_sync_params.clear();
        g.sync_channel.clear();
        g.user_id_present = false;
        g.login_page = false;
    }

    /// Reset completo de sessão LS + identidade (logout / troca de conta).
    pub fn reset_session_state(&self) {
        self.reset_gql_session();
        let mut g = self.inner.lock().unwrap();
        g.contacts.clear();
        g.thread_participants.clear();
        g.self_id = String::new();
        g.cursors.clear();
        g.send_sync_params.clear();
        g.sync_channel.clear();
        g.pending_attachments.clear();
        g.thread_ranges.clear();
        g.fetched_latest_at.clear();
        g.older_exhausted.clear();
    }

    /// Estado honesto após SESSION_EXPIRED detetado (bootstrap/sync/
    /// tasks): `authStatus` deixa de dizer `logged_in`, o cookie
    /// guardado NÃO é limpo (o utilizador pode reimportar/reautenticar
    /// sobre ele; o host distingue o estado pelo `authStatus`).
    fn mark_session_expired(&self, detail: &str) {
        let safe = sanitize_error_text(detail);
        let safe = if safe.is_empty() {
            "SESSION_EXPIRED: sessão do Messenger rejeitada".to_string()
        } else {
            safe
        };
        let mut g = self.inner.lock().unwrap();
        g.auth_state = "session_expired".to_string();
        g.auth_detail = safe;
    }

    fn bootstrap_tokens(&self) -> BridgeResult<()> {
        {
            let g = self.inner.lock().unwrap();
            if !g.fb_dtsg.is_empty() {
                return Ok(());
            }
        }
        let jar = self.cookie_jar();
        let (result, diag) = bootstrap_attempt(&jar, &self.client, &self.config.api_base);
        {
            let mut g = self.inner.lock().unwrap();
            g.user_id_present = diag.user_id_present;
            g.login_page = diag.login_page;
        }
        match result {
            Ok(b) => {
                let mut g = self.inner.lock().unwrap();
                g.jar_cookie = b.jar_cookie;
                g.lsd = b.lsd;
                g.fb_dtsg = b.fb_dtsg;
                g.jazoest = b.jazoest;
                if g.device_id.is_empty() {
                    g.device_id = b.device_id;
                }
                if g.schema_version.is_none() {
                    g.schema_version = b.schema_version;
                }
                if g.sync_params.is_empty() {
                    g.sync_params = b.sync_params;
                }
                // Bootstrap fresco e validado (não é página de login):
                // sessão ativa — repõe logged_in mesmo após um
                // session_expired anterior.
                g.auth_state = "logged_in".to_string();
                g.auth_detail = "sessão Messenger ativa".to_string();
                Ok(())
            }
            Err(e) => {
                if e.message.starts_with(SESSION_PREFIX) {
                    self.mark_session_expired(&e.message);
                }
                Err(e)
            }
        }
    }

    /// Validação leve histórica (testes): probe com o candidato; base
    /// morta -> 502 "não foi possível contactar a base do Messenger: ...".
    pub fn validate_cookie(&self, cookie: &str) -> BridgeResult<()> {
        probe_session_with_cookie(cookie, &self.client, &self.config.api_base)?;
        Ok(())
    }

    /// Grava cookie + sessão bootstrapped sob lock (conta nova limpa caches).
    pub fn adopt_bootstrap(&self, cookie: String, b: Bootstrapped) {
        let self_id = cookie_value(&cookie, "c_user");
        let mut g = self.inner.lock().unwrap();
        g.cookie = cookie;
        g.self_id = self_id;
        g.jar_cookie = b.jar_cookie;
        g.lsd = b.lsd;
        g.fb_dtsg = b.fb_dtsg;
        g.jazoest = b.jazoest;
        g.device_id = b.device_id;
        g.schema_version = b.schema_version;
        g.sync_params = b.sync_params;
        g.user_id_present = b.user_id.is_some();
        g.login_page = false;
        g.threads.clear();
        g.messages_by_thread.clear();
        g.contacts.clear();
        g.thread_participants.clear();
        g.cursors.clear();
        g.send_sync_params.clear();
        g.sync_channel.clear();
        g.pending_attachments.clear();
        g.thread_ranges.clear();
        g.fetched_latest_at.clear();
        g.older_exhausted.clear();
        g.first_sync_done = false;
        g.auth_state = "logged_in".to_string();
        g.auth_detail = "cookie importado — sessão Messenger ativa".to_string();
    }

    fn next_offline_id(&self) -> u64 {
        let mut g = self.inner.lock().unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0);
        let candidate = offline_candidate(now_ms(), nanos ^ g.offline_counter.wrapping_mul(2654435761));
        let next = if candidate > g.offline_counter {
            candidate
        } else {
            g.offline_counter + 1
        };
        g.offline_counter = next;
        next
    }

    /// Bootstrap para diagnóstico: corre o bootstrap real (se falta
    /// `fb_dtsg`) e devolve um snapshot booleano mesmo em falha (o
    /// doctor reporta os agregados e sai 2 sem correr variantes).
    /// Valores internos (versão/canais) só servem para montar as
    /// variantes — nunca são impressos pelo doctor.
    pub(crate) fn doctor_bootstrap(&self) -> DoctorBootstrap {
        let (bootstrap_ok, bootstrap_error_status, bootstrap_error) =
            match self.bootstrap_tokens() {
                Ok(()) => (true, None, None),
                Err(e) => (
                    false,
                    Some(e.status),
                    Some(sanitize_error_text(&e.message)),
                ),
            };
        let g = self.inner.lock().unwrap();
        let jar = if g.jar_cookie.is_empty() {
            g.cookie.clone()
        } else {
            g.jar_cookie.clone()
        };
        let datr_present = !cookie_value(&jar, "datr").is_empty()
            || !cookie_value(&g.cookie, "datr").is_empty();
        let cookie_count = jar
            .split(';')
            .filter(|p| p.trim().contains('='))
            .count();
        DoctorBootstrap {
            cookie_present: !g.cookie.is_empty(),
            fb_dtsg_present: !g.fb_dtsg.is_empty(),
            lsd_present: !g.lsd.is_empty(),
            jar_present: !g.jar_cookie.is_empty(),
            device_id_present: !g.device_id.is_empty(),
            user_id_present: g.user_id_present,
            login_page: g.login_page,
            version_present: g.schema_version.map(|v| v > 0).unwrap_or(false),
            schema_version: g.schema_version,
            sync_params_channels: g.sync_params.clone(),
            datr_present,
            cookie_count,
            bootstrap_ok,
            bootstrap_error_status,
            bootstrap_error,
        }
    }

    /// POST LS único (sync type 1/2 ou batch de tasks type 3).
    /// Snapshot sob lock curto; a rede corre sem lock.
    pub fn post_ls(
        &self,
        request_type: i64,
        payload: Value,
        referer_path: &str,
    ) -> BridgeResult<Vec<LsCall>> {
        let raw = self.post_ls_raw(
            request_type,
            payload,
            referer_path,
            &LsPostOptions::default(),
        )?;
        if raw.session_expired {
            let err = session_expired(raw.http_status);
            self.mark_session_expired(&err.message);
            return Err(err);
        }
        if let Some(msg) = raw.error_message {
            // O mapeamento por palavras-chave só existia no ramo
            // HTTP 2xx-com-errors; fora dele mantém-se o 502 genérico.
            let lower = msg.to_lowercase();
            if (200..300).contains(&raw.http_status)
                && (lower.contains("login")
                    || lower.contains("session")
                    || lower.contains("checkpoint")
                    || lower.contains("unauthorized"))
            {
                let err = session_expired(raw.http_status);
                self.mark_session_expired(&err.message);
                return Err(err);
            }
            return Err(BridgeError::bad_gateway(format!(
                "Messenger GraphQL {}: {msg}",
                raw.http_status
            )));
        }
        Ok(raw.calls)
    }

    /// Núcleo cru do POST LS (uso do doctor): devolve outcome com
    /// status HTTP e erro sanitizado em vez de `BridgeError`, para o
    /// diagnóstico não perder a forma da resposta. Erros de
    /// transporte/bootstrap e de parse não-2xx continuam `Err`
    /// (mesmas mensagens de antes).
    pub(crate) fn post_ls_raw(
        &self,
        request_type: i64,
        payload: Value,
        referer_path: &str,
        opts: &LsPostOptions,
    ) -> BridgeResult<LsPostOutcome> {
        self.bootstrap_tokens()?;
        let (jar, lsd, fb_dtsg, jazoest, device_id, req) = {
            let jar = self.cookie_jar();
            let mut g = self.inner.lock().unwrap();
            g.req_counter += 1;
            if g.device_id.is_empty() {
                g.device_id = pseudo_uuid();
            }
            (
                jar,
                g.lsd.clone(),
                g.fb_dtsg.clone(),
                g.jazoest.clone(),
                g.device_id.clone(),
                g.req_counter,
            )
        };
        let payload_str = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
        let request_payload = if opts.payload_as_object {
            payload.clone()
        } else {
            Value::String(payload_str)
        };
        let request_type_value = if opts.request_type_as_string {
            json!(request_type.to_string())
        } else {
            json!(request_type)
        };
        let outer = json!({
            "deviceId": device_id,
            "includeChatVisibility": false,
            "requestId": req,
            "requestPayload": request_payload,
            "requestType": request_type_value,
        });
        let origin = self.origin();
        let header_origin = opts
            .origin_override
            .clone()
            .unwrap_or_else(|| origin.clone());
        let params: Vec<(String, String)> = vec![
            ("fb_dtsg".into(), fb_dtsg),
            ("jazoest".into(), jazoest),
            ("lsd".into(), lsd.clone()),
            ("__req".into(), base36(req)),
            ("doc_id".into(), DOC_ID.to_string()),
            ("fb_api_req_friendly_name".into(), FRIENDLY.to_string()),
            (
                "variables".into(),
                serde_json::to_string(&outer).unwrap_or_else(|_| "{}".into()),
            ),
        ];
        let url = format!("{origin}/api/graphql/");
        let mut builder = self
            .client
            .post(&url)
            .header("Cookie", &jar)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "*/*")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Origin", &header_origin)
            .header("Referer", format!("{header_origin}{referer_path}"))
            .header("X-Fb-Lsd", &lsd)
            .header("X-Fb-Friendly-Name", FRIENDLY)
            .header("Sec-Fetch-Site", "same-origin")
            .header("Sec-Fetch-Mode", "cors")
            .header("Sec-Fetch-Dest", "empty")
            .header("X-Requested-With", "XMLHttpRequest")
            .form(&params);
        let csrf = cookie_value(&jar, "csrftoken");
        if !csrf.is_empty() {
            builder = builder.header("X-CSRFToken", csrf);
        }
        let res = builder.send().map_err(|e| {
            BridgeError::bad_gateway(format!(
                "não foi possível contactar a base do Messenger: {e}"
            ))
        })?;
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        self.absorb_response(&headers);
        let text = res.text().unwrap_or_default();
        let cleaned = text.trim_start().trim_start_matches("for (;;);");
        let parsed: Value = match serde_json::from_str(cleaned) {
            Ok(v) => v,
            Err(_) => {
                if status == 401 || status == 403 || looks_like_login_page(&text) {
                    self.mark_session_expired(&session_expired(status).message);
                    return Ok(LsPostOutcome {
                        http_status: status,
                        calls: Vec::new(),
                        error_message: None,
                        session_expired: true,
                    });
                }
                return Err(BridgeError::bad_gateway(format!(
                    "Messenger GraphQL {status}: {}",
                    sanitized_snippet(&text, 160)
                )));
            }
        };
        if !(200..300).contains(&status) {
            if status == 401 || status == 403 {
                self.mark_session_expired(&session_expired(status).message);
                return Ok(LsPostOutcome {
                    http_status: status,
                    calls: Vec::new(),
                    error_message: None,
                    session_expired: true,
                });
            }
            let msg =
                graphql_error_message(&parsed).unwrap_or_else(|| sanitized_snippet(&text, 160));
            return Ok(LsPostOutcome {
                http_status: status,
                calls: Vec::new(),
                error_message: Some(msg),
                session_expired: false,
            });
        }
        if let Some(msg) = graphql_error_message(&parsed) {
            return Ok(LsPostOutcome {
                http_status: status,
                calls: Vec::new(),
                error_message: Some(msg),
                session_expired: false,
            });
        }
        Ok(LsPostOutcome {
            http_status: status,
            calls: collect_calls_from_graphql(&parsed),
            error_message: None,
            session_expired: false,
        })
    }

    fn post_tasks(
        &self,
        tasks: Vec<(String, String, Value)>,
    ) -> BridgeResult<Vec<LsCall>> {
        let version = {
            let g = self.inner.lock().unwrap();
            g.schema_version.filter(|v| *v > 0)
        };
        let Some(version) = version else {
            return Err(ls_version_not_found());
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let (first_task_id, counter) = {
            let mut g = self.inner.lock().unwrap();
            let first = g.req_counter + 1;
            g.req_counter += tasks.len() as u64;
            (first, g.req_counter)
        };
        let entropy = nanos ^ counter.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let epoch_id = task_epoch_id(now_ms(), entropy);
        let batch = build_task_batch(&tasks, &version.to_string(), epoch_id, first_task_id);
        self.post_ls(3, batch, "/messages/")
    }

    pub fn apply_calls(&self, calls: Vec<LsCall>) -> Vec<Value> {
        let mut g = self.inner.lock().unwrap();
        apply_to_inner(&mut g, &calls)
    }

    fn broadcast_fresh(&self, fresh: Vec<Value>) {
        for m in fresh {
            self.broadcast(json!({
                "type": "message.created",
                "conversationId": m.get("conversationId").cloned().unwrap_or(Value::Null),
                "message": m,
            }));
        }
    }

    pub fn sync_now(self: &Arc<Self>) -> BridgeResult<()> {
        let (has_cookie, was_first) = {
            let mut g = self.inner.lock().unwrap();
            if g.cookie.is_empty() || g.syncing {
                return Ok(());
            }
            g.syncing = true;
            (true, g.first_sync_done)
        };
        let _ = has_cookie;
        let result = self.sync_inner(was_first);
        {
            let mut g = self.inner.lock().unwrap();
            g.syncing = false;
            if result.is_ok() {
                g.first_sync_done = true;
            }
        }
        result
    }

    fn sync_inner(&self, was_first: bool) -> BridgeResult<()> {
        self.bootstrap_tokens()?;
        // Nunca `version: 0` silencioso no 1.º sync: sem VersionID
        // não-zero extraído, erro claro antes de qualquer POST.
        let version = {
            let g = self.inner.lock().unwrap();
            g.schema_version.filter(|v| *v > 0)
        };
        let Some(version) = version else {
            return Err(ls_version_not_found());
        };
        for (db, max_iter) in [(1i64, 25usize), (2i64, 15usize)] {
            let mut prev_cursor = String::new();
            for _ in 0..max_iter {
                let (cursor, stored_send, stored_channel, channels) = {
                    let g = self.inner.lock().unwrap();
                    (
                        g.cursors.get(&db).cloned(),
                        g.send_sync_params.get(&db).copied(),
                        g.sync_channel.get(&db).copied(),
                        g.sync_params.clone(),
                    )
                };
                // Flag/canal do último bloco; sem bloco ainda, estado
                // inicial da base (db1 com mailbox se extraído — exigido
                // pelo endpoint atual no preload, ver sync_initial_state;
                // db2 com contact). Canal ausente no bloco mantém o
                // anterior (fallback conservador para o inicial da base).
                let (init_send, init_channel) = sync_initial_state(db, &channels);
                let send_flag = stored_send.unwrap_or(init_send);
                let channel = stored_channel.or(init_channel);
                let has_cursor = cursor
                    .as_ref()
                    .and_then(|c| c.as_str())
                    .map(|s| !s.is_empty() && s != "dummy_cursor")
                    .unwrap_or(false);
                let payload = build_sync_payload(
                    db, version, &cursor, send_flag, channel, &channels,
                );
                let request_type = if has_cursor { 2 } else { 1 };
                let calls = self.post_ls(request_type, payload, "/messages/")?;
                if calls.is_empty() {
                    break;
                }
                let cursor_info = extract_cursor(&calls, db);
                let fresh = self.apply_calls(calls);
                if was_first {
                    self.broadcast_fresh(fresh);
                }
                let Some((_db, current, next, _send, _channel)) = cursor_info else {
                    break;
                };
                if next.is_empty() || next == "dummy_cursor" || next == current || next == prev_cursor {
                    break;
                }
                prev_cursor = next;
            }
        }
        // Fallback: db1 sem threads -> FetchThreadsTask uma vez.
        let no_threads = self.inner.lock().unwrap().threads.is_empty();
        if no_threads {
            let cursor = self
                .inner
                .lock()
                .unwrap()
                .cursors
                .get(&1)
                .cloned()
                .unwrap_or(Value::Null);
            let payload = build_fetch_threads_payload(cursor);
            let calls = self.post_tasks(vec![("145".into(), "trq".into(), payload)])?;
            if !calls.is_empty() {
                let fresh = self.apply_calls(calls);
                if was_first {
                    self.broadcast_fresh(fresh);
                }
            }
        }
        Ok(())
    }

    /// Mensagens da thread com a janela mais recente garantida:
    /// a cache do snapshot de inbox pode terminar antes da última
    /// atividade da thread (era este o bug "carrega as antigas") —
    /// nesse caso (e quando a cache está vazia) pede a janela que
    /// termina em `thread.ts` via task 228, com o cursor db1
    /// corrente, como a referência. Sem cookie devolve a cache
    /// (vazia) sem rede. Com cache não-vazia, uma falha da task 228
    /// degrada para a cache em vez de falhar a abertura.
    pub fn fetch_thread_messages(
        self: &Arc<Self>,
        ext: &str,
    ) -> BridgeResult<Vec<Value>> {
        let (mut cached, mut thread_ts, has_cookie, mut cursor1) = {
            let mut g = self.inner.lock().unwrap();
            refresh_cached_authors(&mut g);
            (
                g.messages_by_thread.get(ext).cloned(),
                g.threads.get(ext).map(|t| t.ts),
                !g.cookie.is_empty(),
                g.cursors
                    .get(&1)
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            )
        };
        if !has_cookie {
            return Ok(cached.unwrap_or_default());
        }
        if cached.as_ref().map(|v| v.is_empty()).unwrap_or(true) {
            self.sync_now()?;
            let mut g = self.inner.lock().unwrap();
            refresh_cached_authors(&mut g);
            cached = g.messages_by_thread.get(ext).cloned();
            thread_ts = g.threads.get(ext).map(|t| t.ts);
            cursor1 = g
                .cursors
                .get(&1)
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
        let cached = cached.unwrap_or_default();
        let thread_ts = thread_ts.unwrap_or(0);
        let cached_max = cached
            .iter()
            .filter_map(|m| m.get("ts").and_then(crate::ls::num_i64))
            .max()
            .unwrap_or(0);
        let attempted = {
            let g = self.inner.lock().unwrap();
            g.fetched_latest_at.get(ext).copied()
        };
        let has_placeholder = cached.iter().any(|m| {
            m.get("text").and_then(|v| v.as_str()) == Some("[anexo]")
        });
        if !latest_fetch_needed(cached_max, thread_ts, attempted, has_placeholder) {
            return Ok(cached);
        }
        let Ok(thread_key) = ext.parse::<i64>() else {
            return Ok(cached);
        };
        // Âncora no fim da janela pretendida (última atividade);
        // +1 inclui a mensagem exatamente nesse timestamp.
        let ref_ts = if thread_ts > 0 {
            thread_ts.saturating_add(1)
        } else if cached_max > 0 {
            cached_max.saturating_add(1)
        } else {
            now_ms().saturating_add(1)
        };
        let payload = build_fetch_messages_payload(
            thread_key,
            ref_ts,
            "",
            cursor1.as_deref().unwrap_or(""),
        );
        let first_done = self.inner.lock().unwrap().first_sync_done;
        let result = self.post_tasks(vec![(
            "228".into(),
            format!("mrq.{thread_key}"),
            payload,
        )]);
        match result {
            Ok(calls) => {
                if !calls.is_empty() {
                    let fresh = self.apply_calls(calls);
                    if first_done {
                        self.broadcast_fresh(fresh);
                    }
                }
            }
            Err(e) => {
                if cached.is_empty() {
                    return Err(e);
                }
                // Cache não-vazia: degrada para ela (a tentativa fica
                // registada até a thread ter atividade mais nova).
            }
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.fetched_latest_at.insert(ext.to_string(), thread_ts);
        }
        let mut g = self.inner.lock().unwrap();
        refresh_cached_authors(&mut g);
        Ok(g.messages_by_thread.get(ext).cloned().unwrap_or_default())
    }

    /// Histórico mais antigo que a cache (backfill da referência):
    /// task 228 com âncora no ts/id da mensagem mais antiga em cache
    /// e cursor db1. Só avança quando a janela não está cheia
    /// (`MAX_CACHED_MESSAGES`, senão as antigas novas seriam
    /// truncadas de imediato), o intervalo LS não diz que já não há
    /// mais antes, e uma tentativa anterior não esgotou o histórico.
    pub fn fetch_older_thread_messages(
        self: &Arc<Self>,
        ext: &str,
    ) -> BridgeResult<Vec<Value>> {
        let (cached, has_cookie, cursor1, exhausted, has_more_before) = {
            let mut g = self.inner.lock().unwrap();
            refresh_cached_authors(&mut g);
            (
                g.messages_by_thread.get(ext).cloned().unwrap_or_default(),
                !g.cookie.is_empty(),
                g.cursors
                    .get(&1)
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                g.older_exhausted.contains(ext),
                g.thread_ranges
                    .get(ext)
                    .and_then(|r| r.has_more_before),
            )
        };
        if !has_cookie || cached.is_empty() || exhausted {
            return Ok(cached);
        }
        if has_more_before == Some(false) || cached.len() >= MAX_CACHED_MESSAGES {
            return Ok(cached);
        }
        let Ok(thread_key) = ext.parse::<i64>() else {
            return Ok(cached);
        };
        let oldest_ts = cached
            .first()
            .and_then(|m| m.get("ts").and_then(crate::ls::num_i64))
            .unwrap_or(0);
        let oldest_raw = cached
            .first()
            .and_then(|m| m.get("id").and_then(|v| v.as_str()))
            .map(|id| raw_message_id(id, ext))
            .unwrap_or_default();
        if oldest_ts <= 0 {
            return Ok(cached);
        }
        let before_ids: std::collections::HashSet<String> = cached
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect();
        let payload = build_fetch_messages_payload(
            thread_key,
            oldest_ts,
            &oldest_raw,
            cursor1.as_deref().unwrap_or(""),
        );
        let first_done = self.inner.lock().unwrap().first_sync_done;
        let calls = self.post_tasks(vec![(
            "228".into(),
            format!("mrq.{thread_key}"),
            payload,
        )])?;
        if !calls.is_empty() {
            let fresh = self.apply_calls(calls);
            if first_done {
                self.broadcast_fresh(fresh);
            }
        }
        let result = {
            let mut g = self.inner.lock().unwrap();
            refresh_cached_authors(&mut g);
            g.messages_by_thread.get(ext).cloned().unwrap_or_default()
        };
        let added = result
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
            .filter(|id| !before_ids.contains(*id))
            .count();
        if added == 0 {
            let mut g = self.inner.lock().unwrap();
            g.older_exhausted.insert(ext.to_string());
            if let Some(r) = g.thread_ranges.get_mut(ext) {
                r.has_more_before = Some(false);
            }
        }
        Ok(result)
    }

    pub fn send_text(
        &self,
        ext: &str,
        text: &str,
        reply_source: Option<String>,
    ) -> BridgeResult<String> {
        let thread_key: i64 = ext.parse().map_err(|_| {
            BridgeError::bad_request(format!("thread_key não numérico: {ext}"))
        })?;
        let offline = self.next_offline_id();
        let payload = build_send_payload(thread_key, &offline.to_string(), text, reply_source);
        let calls = self.post_tasks(vec![("46".into(), ext.to_string(), payload)])?;
        let fresh = self.apply_calls(calls);
        // Se a resposta já inseriu a mensagem out com este texto, usa o id dela.
        for m in fresh.iter().rev() {
            if m.get("side").and_then(|s| s.as_str()) == Some("out")
                && m.get("text").and_then(|t| t.as_str()) == Some(text)
            {
                if let Some(id) = m.get("id").and_then(|i| i.as_str()) {
                    return Ok(id.to_string());
                }
            }
        }
        Ok(format!("{ext}:out-{offline}"))
    }

    pub fn mark_read(&self, ext: &str, watermark: i64) -> BridgeResult<i64> {
        let thread_key: i64 = ext.parse().map_err(|_| {
            BridgeError::bad_request(format!("thread_key não numérico: {ext}"))
        })?;
        let payload = json!({
            "thread_id": thread_key,
            "last_read_watermark_ts": watermark,
            "sync_group": 1,
        });
        let calls = self.post_tasks(vec![("21".into(), ext.to_string(), payload)])?;
        if !calls.is_empty() {
            self.apply_calls(calls);
        }
        let mut g = self.inner.lock().unwrap();
        let stored = match g.threads.get_mut(ext) {
            Some(t) => {
                t.watermark = t.watermark.max(watermark);
                t.unread = 0;
                t.watermark
            }
            None => watermark,
        };
        Ok(stored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ContactInfo;
    use std::io::{Read, Write};
    use std::time::Duration;

    fn app_with_base(api_base: &str) -> Arc<App> {
        let cfg = crate::config::Config {
            port: 0,
            api_base: api_base.to_string(),
            session_dir: std::env::temp_dir(),
            poll_ms: 0,
            stdio: false,
            bridge_token: None,
            doctor: false,
        };
        App::new(cfg)
    }

    #[test]
    fn validate_cookie_rede_morta_e_502() {
        // Porta 1 de loopback: nada escuta -> erro de rede -> 502 honesto.
        let app = app_with_base("http://127.0.0.1:1");
        let err = app.validate_cookie("c_user=123; xs=fake").unwrap_err();
        assert_eq!(err.status, 502);
        assert!(err.message.contains("não foi possível contactar"), "{}", err.message);
    }

    #[test]
    fn extracao_tokens_puro_e_escapado() {
        let html = r#"{"LSD",[],{"token":"lsd123"}}"#;
        assert_eq!(extract_lsd(html), "lsd123");
        let esc = r#"\"LSD\",[],{\"token\":\"lsdEsc\"}"#;
        assert_eq!(extract_lsd(esc), "lsdEsc");
        let dtsg = r#"DTSGInitialData",[],{"token":"dtsg123"}"#;
        assert_eq!(extract_fb_dtsg(dtsg), "dtsg123");
        let dtsg2 = r#"\"fb_dtsg\":\"tok2\""#;
        assert_eq!(extract_fb_dtsg(dtsg2), "tok2");
        // Canónico DTSGInitData tem prioridade sobre DTSGInitialData,
        // mesmo aparecendo depois na página (ordem dos needles).
        let both = r#"DTSGInitialData",[],{"token":"oldTok"} DTSGInitData",[],{"token":"newTok"}"#;
        assert_eq!(extract_fb_dtsg(both), "newTok");
        assert_eq!(jazoest_of("dtsg123"), format!("2{}", "dtsg123".encode_utf16().map(u32::from).sum::<u32>()));
        let dev = r#"{"device_id":"dev-9"}"#;
        assert_eq!(extract_device_id(dev), "dev-9");
        // Canónico MqttWebDeviceID.clientID vence deviceId genérico anterior.
        let mqtt = r#"{"deviceId":"wrong"} MqttWebDeviceID",[],{"clientID":"dev-canon"}"#;
        assert_eq!(extract_device_id(mqtt), "dev-canon");
        assert_eq!(extract_schema_version(r#"{"schemaVersion": 42}"#), Some(42));
        assert_eq!(extract_schema_version(r#"\"schemaVersion\":7"#), Some(7));
        // schemaVersion como string entre aspas também serve (fallback).
        assert_eq!(extract_schema_version(r#"{"schemaVersion":"42"}"#), Some(42));
        assert_eq!(extract_schema_version(r#"\"schemaVersion\":\"43\""#), Some(43));
    }

    #[test]
    fn versao_ls_preloader_lsversion_e_prioridades() {
        // Preloader canónico (requestPayload como string JSON escapada)
        // vence o schemaVersion que aparece antes na página.
        let pre = r#"{"schemaVersion":111} adp_LSPlatformGraphQLLightspeedRequestXYZ {"variables":{"requestPayload":"{\"database\":1,\"version\":987654321}"},"schemaVersion":222}"#;
        assert_eq!(extract_ls_version(pre), Some(987654321));
        // Preloader em forma pura (variables.requestPayload objeto-ish):
        // version logo a seguir ao requestPayload na janela do marcador.
        let pre2 = r#"adp_LSPlatformGraphQLLightspeedRequestABC variables requestPayload version 555"#;
        assert_eq!(extract_ls_version(pre2), Some(555));
        // Módulo JS LSVersion: exports="<dígitos>".
        let modjs = r#"__d("LSVersion",[],function(a,b,c,d){c.exports="424242"})"#;
        assert_eq!(extract_ls_version(modjs), Some(424242));
        let modjs2 = r#"__d(\"LSVersion\",[],exports=\"777\")"#;
        assert_eq!(extract_ls_version(modjs2), Some(777));
        // Sem fonte canónica: só o fallback schemaVersion.
        assert_eq!(extract_ls_version(r#"{"schemaVersion":"31337"}"#), Some(31337));
        // Versão zero / ausente -> None (nunca Some(0)).
        assert_eq!(extract_ls_version(r#"{"schemaVersion":0}"#), None);
        assert_eq!(extract_ls_version("<html>sem versao</html>"), None);
    }

    #[test]
    fn user_id_e_deteccao_login() {
        assert_eq!(extract_user_id(r#"{"USER_ID":"0"}"#).as_deref(), Some("0"));
        assert_eq!(extract_user_id(r#"{"USER_ID":"12345"}"#).as_deref(), Some("12345"));
        assert_eq!(extract_user_id(r#"{\"USER_ID\":987}"#).as_deref(), Some("987"));
        assert_eq!(extract_user_id(r#"{\"USER_ID\":\"42\"}"#).as_deref(), Some("42"));
        assert_eq!(extract_user_id("<html>sem user</html>"), None);
        // USER_ID:"0" é login mesmo com fb_dtsg presente.
        assert!(bootstrap_login_page(200, "https://www.facebook.com/messages/", Some("0"), "<html>DTSG", "tok"));
        // USER_ID não-zero não é login, mesmo com marcadores HTML genéricos.
        assert!(!bootstrap_login_page(200, "https://www.facebook.com/messages/", Some("123"), "<!DOCTYPE html>", "tok"));
        // 401/403 e redirect final para login são sempre login.
        assert!(bootstrap_login_page(401, "https://www.facebook.com/messages/", Some("123"), "", "tok"));
        assert!(bootstrap_login_page(403, "https://www.facebook.com/messages/", None, "", "tok"));
        assert!(bootstrap_login_page(200, "https://www.facebook.com/login.php?next=x", Some("123"), "", "tok"));
        assert!(final_url_is_login("https://www.facebook.com/login.php"));
        assert!(!final_url_is_login("https://www.facebook.com/messages/"));
        // Sem USER_ID: heurística antiga (só sem token).
        assert!(bootstrap_login_page(200, "https://www.facebook.com/messages/", None, "<html>login</html>", ""));
        assert!(!bootstrap_login_page(200, "https://www.facebook.com/messages/", None, "<html>ok</html>", "tok"));
    }

    #[test]
    fn sync_params_canais_puro_escapado_e_string() {
        // Forma SSJS pura: tuplo com deps [] ANTES do config — o parser
        // tem de saltar o array e ler o objeto com as chaves de canal.
        let html = r##"x "LSPlatformMessengerSyncParams",[],{"mailbox":"{\"locale\":\"en_US\"}","contact":"ct-string","e2ee":"ee-string"} y"##;
        let ch = extract_sync_params_channels(html);
        assert_eq!(ch.mailbox.as_deref(), Some("{\"locale\":\"en_US\"}"));
        assert_eq!(ch.contact.as_deref(), Some("ct-string"));
        assert_eq!(ch.e2ee.as_deref(), Some("ee-string"));
        assert_eq!(ch.present_names(), ["mailbox", "contact", "e2ee"]);
        assert_eq!(ch.for_channel(1), ch.mailbox.as_deref());
        assert_eq!(ch.for_channel(2), ch.contact.as_deref());
        assert_eq!(ch.for_channel(0), ch.e2ee.as_deref());
        assert_eq!(ch.for_channel(99), None);
        // String com "}" dentro do valor não fecha o objeto cedo.
        let html2 = r#"LSPlatformMessengerSyncParams {"mailbox":"a}b","contact":"c"}"#;
        let ch2 = extract_sync_params_channels(html2);
        assert_eq!(ch2.mailbox.as_deref(), Some("a}b"));
        assert_eq!(ch2.contact.as_deref(), Some("c"));
        // Valor objeto vira string JSON do canal (nunca devolve o config).
        let html3 = r#"LSPlatformMessengerSyncParams {"mailbox":{"locale":"pt_PT"}}"#;
        let ch3 = extract_sync_params_channels(html3);
        assert_eq!(ch3.mailbox.as_deref(), Some("{\"locale\":\"pt_PT\"}"));
        // Forma escapada (config embutido como string JSON): passe único.
        let esc = r##"\"LSPlatformMessengerSyncParams\",[],{\"mailbox\":\"{\\\"locale\\\":\\\"en_US\\\"}\",\"contact\":\"ct-esc\"}"##;
        let ch4 = extract_sync_params_channels(esc);
        assert_eq!(ch4.mailbox.as_deref(), Some("{\"locale\":\"en_US\"}"));
        assert_eq!(ch4.contact.as_deref(), Some("ct-esc"));
        // Sem módulo: canais vazios (sync omite sync_params, não inventa).
        assert!(extract_sync_params_channels("<html>nada</html>").is_empty());
    }

    #[test]
    fn payload_sync_referencia_por_canal() {
        let channels = SyncParamsChannels {
            mailbox: Some("mb".into()),
            contact: Some("ct".into()),
            e2ee: Some("ee".into()),
        };
        // db1 inicial: COM sync_params = string mailbox (confirmado live
        // pelo doctor: sem ela o 1.º sync leva field_exception), sem
        // failure_count. Via estado inicial, não flag solto no teste.
        let (init_send, init_channel) = sync_initial_state(1, &channels);
        assert_eq!((init_send, init_channel), (true, Some(1)));
        let p1 = build_sync_payload(1, 999, &None, init_send, init_channel, &channels);
        assert_eq!(p1["database"], 1);
        assert_eq!(p1["epoch_id"], 0);
        assert_eq!(p1["version"], 999);
        assert_eq!(p1["last_applied_cursor"], Value::Null);
        assert!(p1.get("failure_count").is_none());
        assert_eq!(p1["sync_params"], json!("mb"));
        assert!(p1["sync_params"].is_string());
        // Sem mailbox extraído: estado inicial desliga o flag e omite.
        let sem_mb = SyncParamsChannels {
            mailbox: None,
            contact: Some("ct".into()),
            e2ee: None,
        };
        let (send_sem, ch_sem) = sync_initial_state(1, &sem_mb);
        assert_eq!((send_sem, ch_sem), (false, Some(1)));
        let p1b = build_sync_payload(1, 999, &None, send_sem, ch_sem, &sem_mb);
        assert!(p1b.get("sync_params").is_none());
        assert!(p1b.get("failure_count").is_none());
        // db2 inicial: sync_params = string contact.
        let p2 = build_sync_payload(2, 999, &None, true, Some(2), &channels);
        assert_eq!(p2["sync_params"], json!("ct"));
        assert!(p2["sync_params"].is_string());
        // Continuação com flag do canal mailbox.
        let cur = Some(json!("cur-1"));
        let p3 = build_sync_payload(1, 999, &cur, true, Some(1), &channels);
        assert_eq!(p3["last_applied_cursor"], json!("cur-1"));
        assert_eq!(p3["sync_params"], json!("mb"));
        // Canal e2ee (0) válido; canal desconhecido/sem string omite.
        let p4 = build_sync_payload(104, 999, &None, true, Some(0), &channels);
        assert_eq!(p4["sync_params"], json!("ee"));
        let p5 = build_sync_payload(2, 999, &None, true, Some(2), &SyncParamsChannels::default());
        assert!(p5.get("sync_params").is_none());
        let p6 = build_sync_payload(2, 999, &None, true, None, &channels);
        assert!(p6.get("sync_params").is_none());
        // Estados iniciais por base (db1 mailbox confirmado live; db2 contact).
        assert_eq!(sync_initial_state(1, &channels), (true, Some(1)));
        assert_eq!(sync_initial_state(1, &SyncParamsChannels::default()), (false, Some(1)));
        assert_eq!(sync_initial_state(2, &channels), (true, Some(2)));
        assert_eq!(sync_initial_state(2, &SyncParamsChannels::default()), (false, Some(2)));
    }

    #[test]
    fn extract_cursor_canal_v4_e_v3() {
        let v4 = vec![LsCall {
            name: "LSExecuteFirstBlockForSyncTransactionV4".into(),
            args: vec![
                json!(2), json!(0), json!("cur"), json!("nxt"), json!(7),
                json!(0), json!(true), json!(0), json!(false), json!(2),
            ],
        }];
        let info = extract_cursor(&v4, 2).expect("bloco V4");
        assert_eq!(info, (2, "cur".into(), "nxt".into(), true, Some(2)));
        // v3 sem CurrentSeqID: send no índice 5, canal no índice 8.
        let v3 = vec![LsCall {
            name: "LSExecuteFirstBlockForSyncTransaction".into(),
            args: vec![
                json!(1), json!(0), json!("c"), json!("n"), json!(0),
                json!(true), json!(0), json!(false), json!(0),
            ],
        }];
        let info3 = extract_cursor(&v3, 1).expect("bloco v3");
        assert_eq!(info3, (1, "c".into(), "n".into(), true, Some(0)));
        // Canal null/ausente -> None (caller mantém o anterior).
        let sem_canal = vec![LsCall {
            name: "LSExecuteFirstBlockForSyncTransactionV4".into(),
            args: vec![json!(1), json!(0), json!("c"), json!("n")],
        }];
        assert_eq!(extract_cursor(&sem_canal, 1).unwrap().4, None);
    }

    #[test]
    fn extract_calls_de_resposta_sintetica() {
        let step = json!({ "name": "s", "step": [1, [5, "LSInsertMessage", "oi", null, null, 1001]] });
        let doc = json!({
            "data": { "viewer": { "lightspeed_web_request": {
                "payload": step.to_string(),
                "dependencies": [{ "name": "unused", "value": { "__dr": "LSInsertMessage" } }]
            } } }
        });
        let calls = collect_calls_from_graphql(&doc);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "LSInsertMessage");
        assert_eq!(calls[0].args[3], json!(1001));
    }

    #[test]
    fn graphql_error_preserva_detalhes_e_redige_segredos() {
        let token_longo = "A".repeat(64);
        let id_longo = "12345678901234567890";
        let doc = json!({
            "errors": [{
                "message": format!(
                    "A server error field_exception occured. xs=segredoCurto123 Cookie: {token_longo}"
                ),
                "code": 1675003,
                "extensions": {
                    "summary": "Consistency failure",
                    "api_error_code": 135,
                    "error_subcode": 42,
                    "debug_info": format!("trace {id_longo} fim"),
                    "fbtrace_id": "traceopaco123456789",
                    "cookie": "valorDoCookieQueNaoSai"
                }
            }]
        });
        let msg = graphql_error_message(&doc).expect("há erro");
        // Mensagem principal intacta em primeiro.
        assert!(msg.starts_with("A server error field_exception occured."), "{msg}");
        // Detalhes estruturados presentes.
        assert!(msg.contains("summary=Consistency failure"), "{msg}");
        assert!(msg.contains("api_error_code=135"), "{msg}");
        assert!(msg.contains("error_subcode=42"), "{msg}");
        assert!(msg.contains("code=1675003"), "{msg}");
        // fbtrace_id: só o NOME da chave, nunca o valor.
        assert!(msg.contains("extensions_keys=["), "{msg}");
        assert!(msg.contains("fbtrace_id"), "{msg}");
        assert!(!msg.contains("traceopaco123456789"), "{msg}");
        // Segredos redigidos: valor curto de xs=, token longo opaco,
        // id numérico longo e valor do cookie em extensions.
        assert!(!msg.contains("segredoCurto123"), "{msg}");
        assert!(!msg.contains(&token_longo), "{msg}");
        assert!(!msg.contains(id_longo), "{msg}");
        assert!(!msg.contains("valorDoCookieQueNaoSai"), "{msg}");
        assert!(msg.contains("<redacted>"), "{msg}");
    }

    #[test]
    fn graphql_error_simple_sem_detalhes_e_vazio() {
        // Sem detalhes: só a mensagem (compatível com o comportamento
        // anterior ao sanitizador).
        let doc = json!({ "errors": [{ "message": "A server error field_exception occured. Check server logs for details." }] });
        assert_eq!(
            graphql_error_message(&doc).as_deref(),
            Some("A server error field_exception occured. Check server logs for details.")
        );
        assert_eq!(graphql_error_message(&json!({})), None);
        assert_eq!(graphql_error_message(&json!({ "errors": [] })), None);
        // Sem texto: serialização sanitizada curta.
        let doc2 = json!({ "errors": [{ "code": 1 }] });
        let m2 = graphql_error_message(&doc2).unwrap();
        assert!(m2.contains("1"), "{m2}");
    }

    #[test]
    fn graphql_error_multiplos_e_truncamento() {
        let longo = "erro ".repeat(200);
        let mut errors: Vec<Value> = (0..5)
            .map(|i| json!({ "message": format!("falha {i}"), "code": 100 + i }))
            .collect();
        errors[0]["message"] = json!(longo);
        let doc = json!({ "errors": errors });
        let msg = graphql_error_message(&doc).unwrap();
        assert!(msg.chars().count() <= 1200, "tamanho {} chars", msg.chars().count());
        assert!(msg.contains("(+2 more)"), "{msg}");
        assert!(!msg.contains("\n"), "sem quebras de linha: {msg:?}");
    }

    #[test]
    fn sanitize_remove_atribuicoes_sensiveis_e_opacos() {
        let segredo = "b".repeat(48);
        let s = sanitize_error_text(&format!(
            "falha fb_dtsg=abc123 token: {segredo} ok 123456789012345678 fim"
        ));
        assert!(!s.contains("abc123"), "{s}");
        assert!(!s.contains(&segredo), "{s}");
        assert!(!s.contains("123456789012345678"), "{s}");
        assert!(s.contains("falha"), "{s}");
        assert!(s.contains("fim"), "{s}");
        // JSON escapado: "\"xs\":\"valor\"" também é redigido.
        let s2 = sanitize_error_text(r#"{"xs":"curto123","v":1}"#);
        assert!(!s2.contains("curto123"), "{s2}");
    }

    #[test]
    fn compute_members_grupo_dm_e_self() {
        let mut g = Inner {
            self_id: "1000".into(),
            ..Default::default()
        };
        g.contacts.insert(
            "1000".into(),
            ContactInfo { name: "Marta Silva".into(), avatar_url: "https://x/self.jpg".into() },
        );
        g.contacts.insert(
            "2002".into(),
            ContactInfo { name: "Ana Martins".into(), avatar_url: "https://x/ana.jpg".into() },
        );
        g.contacts.insert(
            "2003".into(),
            ContactInfo { name: "Bruno Reis".into(), avatar_url: String::new() },
        );
        let mut parts: HashMap<String, ParticipantEntry> = HashMap::new();
        parts.insert("1000".into(), ParticipantEntry::default());
        parts.insert(
            "2002".into(),
            ParticipantEntry { is_admin: true, nickname: String::new(), watermark: 0 },
        );
        parts.insert(
            "2003".into(),
            ParticipantEntry { is_admin: false, nickname: "B".into(), watermark: 0 },
        );
        g.thread_participants.insert("g1".into(), parts);
        let members = compute_members(&g, "g1");
        // Self INCLUÍDO com isSelf/avatarUrl, ordenado por nome
        // ("Ana Martins" < "B" nickname do Bruno < "Marta Silva" self).
        assert_eq!(members.len(), 3);
        assert_eq!(members[0]["name"], "Ana Martins");
        assert_eq!(members[0]["role"], "admin");
        assert_eq!(members[0]["avatarUrl"], "https://x/ana.jpg");
        assert_ne!(members[0].get("isSelf"), Some(&Value::Bool(true)));
        assert_eq!(members[1]["name"], "B");
        assert!(members[1].get("role").is_none());
        assert!(members[1].get("avatarUrl").is_none());
        assert_eq!(members[2]["name"], "Marta Silva");
        assert_eq!(members[2]["isSelf"], true);
        assert_eq!(members[2]["avatarUrl"], "https://x/self.jpg");
        // Self sintetizado quando o participante ainda não chegou:
        // utilizador aparece sempre no grupo.
        let mut g3 = Inner { self_id: "1000".into(), ..Default::default() };
        g3.contacts.insert(
            "2002".into(),
            ContactInfo { name: "Ana Martins".into(), avatar_url: "https://x/ana.jpg".into() },
        );
        g3.thread_participants.insert(
            "g2".into(),
            [("2002".to_string(), ParticipantEntry::default())]
                .into_iter()
                .collect(),
        );
        let members3 = compute_members(&g3, "g2");
        assert_eq!(members3.len(), 2);
        let self_m = members3
            .iter()
            .find(|m| m.get("isSelf") == Some(&Value::Bool(true)))
            .expect("self presente");
        assert_eq!(self_m["id"], "1000");
        assert_eq!(self_m["name"], "Eu");

        let t = ThreadInfo::default();
        assert!(is_group_thread(&g, "g1", &t), "2 outros participantes = grupo");
        // DM: só 1 outro participante.
        let mut g2 = Inner { self_id: "1000".into(), ..Default::default() };
        g2.thread_participants.insert(
            "d1".into(),
            [("2002".to_string(), ParticipantEntry::default())].into_iter().collect(),
        );
        assert!(!is_group_thread(&g2, "d1", &ThreadInfo::default()));
    }

    fn args_with(len: usize, sets: &[(usize, Value)]) -> Vec<Value> {
        let mut a: Vec<Value> = vec![Value::Null; len];
        for (i, v) in sets {
            a[*i] = v.clone();
        }
        a
    }

    fn ls_call(name: &str, args: Vec<Value>) -> LsCall {
        LsCall { name: name.to_string(), args }
    }

    fn upsert_msg(text: Option<&str>, thread: i64, ts: i64, id: &str, sender: i64) -> LsCall {
        let mut sets: Vec<(usize, Value)> = vec![
            (3, json!(thread)),
            (5, json!(ts)),
            (8, json!(id)),
            (10, json!(sender)),
        ];
        if let Some(t) = text {
            sets.push((0, json!(t)));
        }
        ls_call("LSUpsertMessage", args_with(82, &sets))
    }

    fn cached_msgs(g: &Inner, thread: &str) -> Vec<Value> {
        g.messages_by_thread.get(thread).cloned().unwrap_or_default()
    }

    #[test]
    fn autores_tardios_refresh_e_author_id() {
        // Ordem real do sync: mensagens primeiro, contactos depois.
        let mut g = Inner { self_id: "1000".into(), ..Default::default() };
        let reply = ls_call(
            "LSUpsertMessage",
            args_with(
                82,
                &[
                    (0, json!("resposta")),
                    (3, json!(1001)),
                    (5, json!(4000)),
                    (8, json!("m3")),
                    (10, json!(2002)),
                    (23, json!("m0")),
                    (28, json!("pergunta")),
                    (29, json!(2003)),
                ],
            ),
        );
        let calls = vec![
            upsert_msg(Some("oi"), 1001, 2000, "m1", 2002),
            upsert_msg(Some("olá"), 1001, 3000, "m2", 1000),
            reply,
            upsert_msg(Some("?"), 1001, 5000, "m4", 9999),
            ls_call(
                "LSVerifyContactRowExists",
                args_with(
                    23,
                    &[
                        (0, json!(2002)),
                        (2, json!("https://x/ana.jpg")),
                        (3, json!("Ana Martins")),
                        (13, json!(false)),
                    ],
                ),
            ),
            ls_call(
                "LSVerifyContactRowExists",
                args_with(
                    23,
                    &[
                        (0, json!(2003)),
                        (3, json!("Bruno Reis")),
                        (13, json!(false)),
                    ],
                ),
            ),
            ls_call(
                "LSVerifyContactRowExists",
                args_with(
                    23,
                    &[
                        (0, json!(1000)),
                        (3, json!("Marta Silva")),
                        (13, json!(true)),
                    ],
                ),
            ),
        ];
        apply_to_inner(&mut g, &calls);
        let msgs = cached_msgs(&g, "1001");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["authorName"], "Ana Martins");
        assert_eq!(msgs[0]["authorId"], "2002");
        assert_eq!(msgs[1]["authorName"], "Marta Silva");
        assert_eq!(msgs[1]["authorId"], "1000");
        assert_eq!(msgs[2]["replyTo"]["author"], "Bruno Reis");
        assert_eq!(msgs[2]["replyTo"]["authorId"], "2003");
        // Sender sem contacto nenhum: nunca "Messenger" como pessoa.
        assert_eq!(msgs[3]["authorName"], "Desconhecido");
        assert_eq!(msgs[3]["authorId"], "9999");
        assert!(msgs.iter().all(|m| m["authorName"] != "Messenger"));
    }

    #[test]
    fn publicacao_xma_so_url_sem_anexo_nem_titulo() {
        let mut g = Inner { self_id: "1000".into(), ..Default::default() };
        g.contacts.insert(
            "2002".into(),
            ContactInfo { name: "Ana Martins".into(), avatar_url: String::new() },
        );
        let wrapped = "https://www.facebook.com/l.php?u=https%3A%2F%2Fexample.com%2Fpost%3Fa%3D1%26b%3D2&h=xyz";
        let calls = vec![
            upsert_msg(None, 1001, 2000, "mX", 2002),
            ls_call(
                "LSInsertXmaAttachment",
                args_with(
                    133,
                    &[
                        (4, json!("https://x/video-da-publicacao.mp4")),
                        (7, json!("video/mp4")),
                        (8, json!("https://x/preview.jpg")),
                        (11, json!("image/jpeg")),
                        (13, json!(172)),
                        (14, json!(306)),
                        (25, json!(1001)),
                        (27, json!(7)),
                        (29, json!(2000)),
                        (30, json!("mX")),
                        (32, json!("FB1")),
                        (58, json!("Título do post")),
                        (59, json!("facebook.com")),
                        (65, json!("https://x/favicon.ico")),
                    ],
                ),
            ),
            ls_call(
                "LSInsertAttachmentItem",
                args_with(
                    53,
                    &[
                        (0, json!("FB1")),
                        (2, json!(1001)),
                        (4, json!("mX")),
                        (8, json!("Título do post")),
                        (9, json!("facebook.com")),
                        (13, json!("https://x/video-da-publicacao.mp4")),
                        (18, json!("https://x/preview.jpg")),
                        (21, json!("image/jpeg")),
                        (22, json!(172)),
                        (23, json!(306)),
                        (49, json!("https://x/favicon.ico")),
                    ],
                ),
            ),
            ls_call(
                "LSInsertAttachmentCta",
                args_with(
                    17,
                    &[
                        (0, json!(1)),
                        (1, json!("FB1")),
                        (3, json!(1001)),
                        (5, json!("mX")),
                        (7, json!("xma_web_url")),
                        (9, json!(wrapped)),
                        (10, json!(wrapped)),
                    ],
                ),
            ),
            ls_call(
                "LSUpdateExtraAttachmentColumns",
                args_with(
                    28,
                    &[
                        (0, json!(1001)),
                        (2, json!("mX")),
                        (3, json!("FB1")),
                        (21, json!("https://x/preview-large.jpg")),
                        (24, json!(344)),
                        (25, json!(612)),
                    ],
                ),
            ),
        ];
        apply_to_inner(&mut g, &calls);
        let msgs = cached_msgs(&g, "1001");
        assert_eq!(msgs.len(), 1);
        let m = &msgs[0];
        // Contrato novo (pedido do utilizador): publicação = SÓ o
        // link em texto. Sem título/subtítulo (nome da conta dona),
        // sem attachment nenhum — nem preview, nem playable/vídeo,
        // nem cartão de download — mesmo com CTA/Item/ExtraUpdates.
        assert_eq!(m["text"], "https://example.com/post?a=1&b=2");
        assert_ne!(m["text"], "[anexo]");
        assert!(!m["text"].as_str().unwrap().contains("Título do post"));
        assert!(m.get("attachments").is_none(), "publicação sem attachments: {m}");
        assert_eq!(g.threads["1001"].preview, m["text"]);
    }

    #[test]
    fn publicacao_com_texto_do_remetente_so_acrescenta_url() {
        // Regressão do pedido do utilizador: com texto próprio, a
        // publicação só acrescenta a URL — nunca o título/nome da
        // conta dona — e nunca gera attachment (nem em Files).
        let mut g = Inner { self_id: "1000".into(), ..Default::default() };
        let xma = |msg: &str, fbid: &str| {
            ls_call(
                "LSInsertXmaAttachment",
                args_with(
                    133,
                    &[
                        (4, json!("https://x/video.mp4")),
                        (8, json!("https://x/preview.jpg")),
                        (25, json!(1001)),
                        (27, json!(7)),
                        (29, json!(2000)),
                        (30, json!(msg)),
                        (32, json!(fbid)),
                        (58, json!("Nome Da Conta Dona")),
                        (59, json!("facebook.com")),
                    ],
                ),
            )
        };
        let cta = |msg: &str, fbid: &str, url: &str| {
            ls_call(
                "LSInsertAttachmentCta",
                args_with(
                    17,
                    &[
                        (1, json!(fbid)),
                        (3, json!(1001)),
                        (5, json!(msg)),
                        (7, json!("xma_web_url")),
                        (9, json!(url)),
                    ],
                ),
            )
        };
        let calls = vec![
            // Texto do remetente + publicação no mesmo bloco.
            upsert_msg(Some("olha isto"), 1001, 2000, "mT", 2002),
            xma("mT", "FBT"),
            cta("mT", "FBT", "https://example.com/t1"),
            // Texto já é a própria URL: não duplicar.
            upsert_msg(Some("https://example.com/t2"), 1001, 3000, "mU", 2002),
            xma("mU", "FBU"),
            cta("mU", "FBU", "https://example.com/t2"),
        ];
        apply_to_inner(&mut g, &calls);
        let msgs = cached_msgs(&g, "1001");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["text"], "olha isto\nhttps://example.com/t1");
        assert!(!msgs[0]["text"].as_str().unwrap().contains("Nome Da Conta"));
        assert!(msgs[0].get("attachments").is_none());
        assert_eq!(msgs[1]["text"], "https://example.com/t2");
        assert!(msgs[1].get("attachments").is_none());

        // Publicação tardia (bloco seguinte) sobre mensagem com texto:
        // a fase C acrescenta só a URL, sem título nem attachment.
        apply_to_inner(&mut g, &[upsert_msg(Some("vê depois"), 1001, 4000, "mV", 2002)]);
        apply_to_inner(
            &mut g,
            &[xma("mV", "FBV"), cta("mV", "FBV", "https://example.com/t3")],
        );
        let msgs = cached_msgs(&g, "1001");
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2]["text"], "vê depois\nhttps://example.com/t3");
        assert!(msgs[2].get("attachments").is_none());
        assert!(msgs.iter().all(|m| m.get("attachments").is_none()));
    }

    #[test]
    fn anexos_blob_antes_e_depois_da_mensagem() {
        let mut g = Inner { self_id: "1000".into(), ..Default::default() };
        // Blob ANTES da mensagem no mesmo bloco (fase A pré-ingere).
        let calls = vec![
            ls_call(
                "LSInsertBlobAttachment",
                args_with(
                    49,
                    &[
                        (0, json!("foto.jpg")),
                        (1, json!(12345)),
                        (3, json!("https://x/foto.jpg")),
                        (6, json!("image/jpeg")),
                        (8, json!("https://x/preview.jpg")),
                        (11, json!("image/jpeg")),
                        (14, json!(480)),
                        (15, json!(912)),
                        (27, json!(1001)),
                        (29, json!(2)),
                        (30, json!("image/jpeg")),
                        (31, json!(2000)),
                        (32, json!("mB")),
                        (34, json!("9001")),
                    ],
                ),
            ),
            upsert_msg(None, 1001, 2000, "mB", 2002),
        ];
        apply_to_inner(&mut g, &calls);
        let msgs = cached_msgs(&g, "1001");
        assert_eq!(msgs.len(), 1);
        assert_ne!(msgs[0]["text"], "[anexo]");
        let atts = msgs[0]["attachments"].as_array().expect("attachments");
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0]["url"], "https://x/foto.jpg");
        assert_eq!(atts[0]["kind"], "image");
        assert_eq!(atts[0]["mimeType"], "image/jpeg");
        assert_eq!(atts[0]["name"], "foto.jpg");
        assert_eq!(atts[0]["sizeBytes"], 12345);
        assert_eq!(atts[0]["width"], 480);
        assert_eq!(atts[0]["height"], 912);
    }

    #[test]
    fn anexos_tardios_em_bloco_seguinte_ligam_a_cache() {
        let mut g = Inner { self_id: "1000".into(), ..Default::default() };
        apply_to_inner(&mut g, &[upsert_msg(None, 1001, 2000, "mL", 2002)]);
        let msgs = cached_msgs(&g, "1001");
        assert_eq!(msgs[0]["text"], "[anexo]");
        assert!(msgs[0].get("attachments").is_none());
        // Bloco seguinte: só anexo + CTA, sem repetir a mensagem.
        let calls = vec![
            ls_call(
                "LSInsertXmaAttachment",
                args_with(
                    133,
                    &[
                        (25, json!(1001)),
                        (29, json!(2000)),
                        (30, json!("mL")),
                        (32, json!("FB9")),
                        (58, json!("Publicação partilhada")),
                    ],
                ),
            ),
            ls_call(
                "LSInsertAttachmentCta",
                args_with(
                    17,
                    &[
                        (1, json!("FB9")),
                        (3, json!(1001)),
                        (5, json!("mL")),
                        (9, json!("https://example.com/p/1")),
                    ],
                ),
            ),
        ];
        apply_to_inner(&mut g, &calls);
        let msgs = cached_msgs(&g, "1001");
        // Publicação tardia: só a URL em texto, sem título nem anexo.
        assert_eq!(msgs[0]["text"], "https://example.com/p/1");
        assert!(msgs[0].get("attachments").is_none());
        assert_eq!(g.threads["1001"].preview, "https://example.com/p/1");
    }

    #[test]
    fn draft_sticker_legado_publicacao_e_vazio() {
        let sticker = AttachmentDraft {
            source: "sticker".into(),
            playable_url: "https://x/s.png".into(),
            playable_mime: "image/png".into(),
            accessibility: "Gato a acenar".into(),
            width: 72,
            height: 72,
            thread_key: "1001".into(),
            message_id: "m1".into(),
            ..Default::default()
        };
        let atts = draft_to_attachments(&sticker);
        let norm = normalize_attachment(&atts[0]).expect("anexo normalizado");
        assert_eq!(norm["kind"], "sticker");
        assert_eq!(norm["name"], "Gato a acenar");
        assert_eq!(draft_visible_lines(&sticker), vec!["Gato a acenar"]);

        // Publicação legacy (AttachmentType 7, como em live) só com
        // descrição: sem attachment/cartão; a descrição fica no texto
        // (fallback sem URL — nunca título).
        let legado = AttachmentDraft {
            source: "legacy".into(),
            attachment_type: 7,
            description: "Texto da publicação partilhada".into(),
            thread_key: "1001".into(),
            message_id: "m2".into(),
            ..Default::default()
        };
        assert!(draft_to_attachments(&legado).is_empty());
        assert_eq!(
            draft_visible_lines(&legado),
            vec!["Texto da publicação partilhada"]
        );

        // Legacy com URL externa (ActionUrl embrulhada) + playable +
        // título da conta: publicação — sem attachment nenhum e
        // texto só com a URL desembrulhada.
        let legado_link = AttachmentDraft {
            source: "legacy".into(),
            attachment_type: 7,
            playable_url: "https://x/poster.mp4".into(),
            playable_mime: "video/mp4".into(),
            preview_url: "https://x/poster.jpg".into(),
            action_url: "https://www.facebook.com/l.php?u=https%3A%2F%2Fexample.com%2Flegacy-post".into(),
            title: "Nome Da Conta".into(),
            subtitle: "facebook.com".into(),
            thread_key: "1001".into(),
            message_id: "m2b".into(),
            ..Default::default()
        };
        assert!(draft_to_attachments(&legado_link).is_empty());
        assert_eq!(
            draft_visible_lines(&legado_link),
            vec!["https://example.com/legacy-post"]
        );

        // XMA com vídeo próprio + link externo + título: o vídeo/preview
        // da publicação NÃO vira attachment (sem download); só a URL.
        let video = AttachmentDraft {
            source: "xma".into(),
            playable_url: "https://x/v.mp4".into(),
            playable_mime: "video/mp4".into(),
            preview_url: "https://x/v.jpg".into(),
            action_url: "https://example.com/post".into(),
            title: "Vídeo do post".into(),
            thread_key: "1001".into(),
            message_id: "m3".into(),
            ..Default::default()
        };
        assert!(draft_to_attachments(&video).is_empty());
        assert_eq!(
            draft_visible_lines(&video),
            vec!["https://example.com/post"]
        );

        let vazio = AttachmentDraft::default();
        assert!(draft_to_attachments(&vazio).is_empty());
        assert!(draft_visible_lines(&vazio).is_empty());
    }

    #[test]
    fn payloads_tasks_fetch_e_epoch_da_referencia() {
        // Epoch: (ms<<22)|rand22 como número; entropia mascarada a 22 bits.
        let e = task_epoch_id(1_790_000_000_000, 0x12345);
        assert_eq!(e, (1_790_000_000_000u64 << 22) | 0x12345);
        assert_eq!(task_epoch_id(1000, u64::MAX) & 0x3f_ffff, 0x3f_ffff);
        let batch = build_task_batch(
            &[("228".into(), "mrq.1001".into(), json!({"a": 1}))],
            "987654321",
            e,
            7,
        );
        assert!(batch["epoch_id"].is_number());
        assert_eq!(batch["epoch_id"], e);
        assert_eq!(batch["version_id"], "987654321");
        assert!(batch.as_object().unwrap().get("data_trace_id").is_none());
        assert_eq!(batch["tasks"][0]["task_id"], 7);
        assert_eq!(batch["tasks"][0]["label"], "228");

        let f = build_fetch_messages_payload(1001, 2001, "m0", "cursor-db1");
        assert_eq!(f["thread_key"], 1001);
        assert_eq!(f["direction"], 0);
        assert_eq!(f["reference_timestamp_ms"], 2001);
        assert_eq!(f["reference_message_id"], "m0");
        assert_eq!(f["sync_group"], 1);
        assert_eq!(f["cursor"], "cursor-db1");

        let t = build_fetch_threads_payload(json!("cur"));
        assert!(t.as_object().unwrap().contains_key("messaging_tag"));
        assert_eq!(t["messaging_tag"], Value::Null);

        let s = build_send_payload(1001, "123", "olá https://x.test", Some("m0".into()));
        assert_eq!(s["source"], 65537);
        assert_eq!(s["initiating_source"], 1);
        assert_eq!(s["otid"], "123");
        assert_eq!(s["text_has_links"], 1);
        assert_eq!(s["reply_metadata"]["reply_type"], 0);
        assert_eq!(s["reply_metadata"]["reply_source_id"], "m0");
        assert!(s.as_object().unwrap().get("attachment_fbids").is_none());

        // /l.php: desembrulha com descodificação; resto intacto.
        assert_eq!(
            remove_lphp("https://www.facebook.com/l.php?u=https%3A%2F%2Fexample.com%2Fa&h=z"),
            "https://example.com/a"
        );
        assert_eq!(
            remove_lphp("https://example.com/x?u=1"),
            "https://example.com/x?u=1"
        );

        // Decisão de fetch das mais recentes.
        assert!(latest_fetch_needed(100, 200, None, false));
        assert!(!latest_fetch_needed(200, 200, None, false));
        assert!(!latest_fetch_needed(100, 200, Some(200), false));
        assert!(latest_fetch_needed(0, 0, None, false));
        // Placeholder "[anexo]" na janela também dispara (uma vez por thread_ts).
        assert!(latest_fetch_needed(200, 200, None, true));
        assert!(!latest_fetch_needed(200, 200, Some(200), true));
        assert_eq!(raw_message_id("1001:m1", "1001"), "m1");
    }

    #[test]
    fn thread_type_ls_prioriza_grupo_e_dm() {
        let mut g = Inner::default();
        let grupo = ls_call(
            "LSDeleteThenInsertThread",
            args_with(90, &[(0, json!(1000)), (7, json!(1001)), (9, json!(2))]),
        );
        let dm = ls_call(
            "LSDeleteThenInsertThread",
            args_with(
                90,
                &[(0, json!(1000)), (7, json!(1002)), (9, json!(1)), (77, json!(99))],
            ),
        );
        apply_to_inner(&mut g, &[grupo, dm]);
        assert!(is_group_thread(&g, "1001", &g.threads["1001"]));
        assert!(!is_group_thread(&g, "1002", &g.threads["1002"]));
    }

    #[test]
    fn ordenacao_e_truncagem_mantem_mais_recentes() {
        let mut g = Inner { self_id: "1000".into(), ..Default::default() };
        // 150 mensagens por ordem inversa de chegada.
        let calls: Vec<LsCall> = (0..150i64)
            .rev()
            .map(|i| {
                upsert_msg(
                    Some(&format!("m{i}")),
                    1001,
                    1000 + i,
                    &format!("id{i}"),
                    2002,
                )
            })
            .collect();
        apply_to_inner(&mut g, &calls);
        let msgs = cached_msgs(&g, "1001");
        assert_eq!(msgs.len(), MAX_CACHED_MESSAGES);
        assert_eq!(msgs.first().unwrap()["ts"], 1050);
        assert_eq!(msgs.last().unwrap()["ts"], 1149);
        assert!(msgs.windows(2).all(|w| {
            w[0]["ts"].as_i64().unwrap() <= w[1]["ts"].as_i64().unwrap()
        }));
    }

    /// Servidor loopback de uma resposta por ligação (ordem dada):
    /// lê o pedido do cliente e escreve a resposta crua seguinte.
    /// Só para testes locais — nunca contacta o exterior.
    fn serve_raw_responses(responses: Vec<String>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            let text = String::from_utf8_lossy(&buf);
                            if let Some(he) = text.find("\r\n\r\n") {
                                let head = &text[..he];
                                let mut cl: usize = 0;
                                for line in head.lines() {
                                    if line
                                        .to_ascii_lowercase()
                                        .starts_with("content-length:")
                                    {
                                        cl = line
                                            .split(':')
                                            .nth(1)
                                            .and_then(|v| v.trim().parse().ok())
                                            .unwrap_or(0);
                                    }
                                }
                                if buf.len().saturating_sub(he + 4) >= cl {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn http_ok(html: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            html.len(),
            html
        )
    }

    fn set_logged_in_cookie(app: &Arc<App>) {
        let mut g = app.inner.lock().unwrap();
        g.cookie = "c_user=123; xs=fake".into();
        g.self_id = "123".into();
        g.auth_state = "logged_in".into();
        g.auth_detail = "sessão restaurada do cookie guardado".into();
    }

    #[test]
    fn bootstrap_rejeita_pagina_login_e_marca_sessao_expirada() {
        // Página de login com fb_dtsg presente (a antiga era aceite):
        // USER_ID:"0" tem de ser SESSION_EXPIRED e authStatus honesto,
        // sem apagar o cookie guardado.
        let html = r##"<html><head><script>DTSGInitData",[],{"token":"dtsg-login"}</script><script>{"LSD",[],{"token":"lsd1"}}</script><script>{"USER_ID":"0"}</script></head><body>login</body></html>"##;
        let app = app_with_base(&serve_raw_responses(vec![http_ok(html)]));
        set_logged_in_cookie(&app);
        let err = app.bootstrap_tokens().unwrap_err();
        assert_eq!(err.status, 502);
        assert!(err.message.contains("SESSION_EXPIRED"), "{}", err.message);
        let g = app.inner.lock().unwrap();
        assert_eq!(g.auth_state, "session_expired");
        assert!(g.auth_detail.contains("SESSION_EXPIRED"), "{}", g.auth_detail);
        assert_eq!(g.cookie, "c_user=123; xs=fake", "cookie guardado não é limpo");
        assert!(g.user_id_present);
        assert!(g.login_page);
    }

    #[test]
    fn bootstrap_pagina_autenticada_sintetica_ok() {
        // USER_ID não-zero + fontes canónicas: DTSGInitData prefere-se
        // mesmo com DTSGInitialData errada antes; deviceId vem do
        // MqttWebDeviceID; versão vem do preloader (não do schemaVersion).
        let html = r##"<html><head><script>DTSGInitialData",[],{"token":"dtsgWRONG"}</script><script>DTSGInitData",[],{"token":"dtsgCANON"}</script><script>{"LSD",[],{"token":"lsd1"}}</script><script>{"USER_ID":"123"}</script><script>{"deviceId":"devWRONG"}</script><script>MqttWebDeviceID",[],{"clientID":"devCANON"}</script><script>adp_LSPlatformGraphQLLightspeedRequestX {"variables":{"requestPayload":"{\"database\":1,\"version\":987654321}"}}</script><script>{"schemaVersion":111}</script><script>"LSPlatformMessengerSyncParams",[],{"mailbox":"mb-str","contact":"ct-str","e2ee":"ee-str"}</script></head><body>ok</body></html>"##;
        let app = app_with_base(&serve_raw_responses(vec![http_ok(html)]));
        set_logged_in_cookie(&app);
        app.bootstrap_tokens().expect("bootstrap autenticado");
        let g = app.inner.lock().unwrap();
        assert_eq!(g.auth_state, "logged_in");
        assert!(g.user_id_present);
        assert!(!g.login_page);
        assert_eq!(g.fb_dtsg, "dtsgCANON");
        assert_eq!(g.device_id, "devCANON");
        assert_eq!(g.schema_version, Some(987654321));
        assert_eq!(g.sync_params.mailbox.as_deref(), Some("mb-str"));
        assert_eq!(g.sync_params.contact.as_deref(), Some("ct-str"));
        assert_eq!(g.sync_params.e2ee.as_deref(), Some("ee-str"));
    }

    #[test]
    fn sync_sem_versao_ls_da_ls_version_not_found() {
        // Sessão válida mas SEM nenhuma fonte de versão (nem preloader,
        // nem LSVersion, nem schemaVersion): o sync falha claro em vez
        // de enviar version:0 — e não faz nenhum POST ao mock depois
        // do GET de bootstrap (só uma resposta preparada).
        let html = r##"<html><head><script>DTSGInitData",[],{"token":"tok"}</script><script>{"USER_ID":"123"}</script></head></html>"##;
        let app = app_with_base(&serve_raw_responses(vec![http_ok(html)]));
        set_logged_in_cookie(&app);
        let err = app.sync_now().unwrap_err();
        assert_eq!(err.status, 502);
        assert!(err.message.contains("LS_VERSION_NOT_FOUND"), "{}", err.message);
    }

    #[test]
    fn post_ls_401_marca_sessao_expirada_sem_limpar_cookie() {
        let resp401 = "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        let app = app_with_base(&serve_raw_responses(vec![resp401.to_string()]));
        {
            let mut g = app.inner.lock().unwrap();
            g.cookie = "c_user=123; xs=fake".into();
            g.self_id = "123".into();
            g.auth_state = "logged_in".into();
            g.fb_dtsg = "tok".into();
            g.jazoest = "2tok".into();
            g.lsd = "lsd".into();
            g.device_id = "dev".into();
            g.schema_version = Some(42);
        }
        let err = app
            .post_ls(1, json!({ "database": 1 }), "/messages/")
            .unwrap_err();
        assert!(err.message.contains("SESSION_EXPIRED"), "{}", err.message);
        let g = app.inner.lock().unwrap();
        assert_eq!(g.auth_state, "session_expired");
        assert_eq!(g.cookie, "c_user=123; xs=fake");
    }

    #[test]
    fn offline_id_monotonico() {
        let app = app_with_base("http://127.0.0.1:1");
        let a = app.next_offline_id();
        let b = app.next_offline_id();
        assert!(b > a, "offline id nunca recua: {a} -> {b}");
    }
}
