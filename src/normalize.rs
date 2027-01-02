// Porte puro de normalize.mjs + common/normalize.mjs (Node) para Rust.
// Funções puras sobre JSON; o cliente de rede vive isolado em
// messenger.rs. Semântica JS replicada de propósito (nullish `??`,
// Number(...), trim, nomes inválidos).
use serde_json::{json, Map, Value};

pub const PROVIDER_ID: &str = "com.strawberry.messenger";
pub const PLATFORM_NAME: &str = "Messenger";
pub const CAPABILITIES: [&str; 2] = ["sendText", "readReceipts"];

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `Number(value)` no sentido de JS, limitado ao que estes payloads trazem.
pub fn js_number(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok()
            }
        }
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// `String(value)` para escalares; `None` para null/undefined/objetos.
pub fn js_string(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_object().and_then(|o| o.get(key))
}

/// Timestamps do Messenger web podem vir em ms ou µs (string ou número).
/// Limiar 1e14: ms atuais (~1,79e12) passariam um limiar de 1e11 e seriam
/// divididos por engano. Qual a unidade real só as fixtures
/// da Fase 0 confirmam — isto é heurística provisória, não facto medido.
pub fn ts_ms(value: Option<&Value>, fallback: i64) -> i64 {
    match js_number(value) {
        Some(n) if n.is_finite() && n > 0.0 => {
            if n > 1e14 {
                (n / 1000.0).round() as i64
            } else {
                n.round() as i64
            }
        }
        _ => fallback,
    }
}

const TONES: [&str; 5] = ["peach", "berry", "plum", "mint", "sky"];

pub fn tone_for(seed: &str) -> &'static str {
    let mut h: u32 = 0;
    // charCodeAt itera unidades UTF-16.
    for u in seed.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(u as u32);
    }
    TONES[(h % 5) as usize]
}

pub fn initials_of(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    if words.is_empty() {
        return "?".to_string();
    }
    if words.len() == 1 {
        return words[0].chars().take(2).collect::<String>().to_uppercase();
    }
    let first: String = words[0].chars().take(1).collect();
    let last: String = words[words.len() - 1].chars().take(1).collect();
    format!("{first}{last}").to_uppercase()
}

fn local_dt(ts: i64) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::TimeZone::timestamp_millis_opt(&chrono::Local, ts).single()
}

pub fn time_label(ts: i64) -> String {
    match local_dt(ts) {
        Some(d) => d.format("%H:%M").to_string(),
        None => String::new(),
    }
}

/// Grupo da sidebar + etiqueta de hora, à maneira do Kitchen Sink.
pub fn group_label_for(ts: i64, now: i64) -> &'static str {
    let (Some(d), Some(n)) = (local_dt(ts), local_dt(now)) else {
        return "Earlier";
    };
    let today = n.date_naive().and_hms_opt(0, 0, 0).unwrap();
    let yesterday = today - chrono::Duration::days(1);
    let dm = d.naive_local();
    if dm >= today {
        "Today"
    } else if dm >= yesterday {
        "Yesterday"
    } else {
        "Earlier"
    }
}

pub fn last_at_label_for(ts: i64, now: i64) -> String {
    let group = group_label_for(ts, now);
    if group == "Today" {
        return time_label(ts);
    }
    if group == "Yesterday" {
        return "Yesterday".to_string();
    }
    match local_dt(ts) {
        Some(d) => {
            let diff_days = (now - ts) as f64 / 86_400_000.0;
            if diff_days < 7.0 {
                d.format("%a").to_string()
            } else {
                d.format("%d %b").to_string()
            }
        }
        None => String::new(),
    }
}

pub fn format_attachment_meta(content_type: Option<&str>, size_bytes: Option<i64>) -> String {
    let ct = content_type.unwrap_or("ficheiro");
    // JS: split("/").pop() — sem "/" devolve a string toda.
    let kind = ct.rsplit('/').next().unwrap_or("FILE").to_uppercase();
    match size_bytes {
        Some(n) if n != 0 => format!(
            "{kind} · {} KB",
            (n as f64 / 1024.0).round().max(1.0) as i64
        ),
        _ => kind,
    }
}

pub struct ConversationInput {
    pub external_id: String,
    pub title: String,
    pub unread: i64,
    pub ts: i64,
    pub preview: String,
    pub kind: String,
    pub members: Vec<Value>,
    pub last_outbound_ts: Option<i64>,
    pub avatar_url: Option<String>,
}

pub fn build_conversation(input: &ConversationInput, now: i64) -> Value {
    let mut m = Map::new();
    m.insert(
        "id".into(),
        json!(format!("{PROVIDER_ID}:{}", input.external_id)),
    );
    m.insert("providerId".into(), json!(PROVIDER_ID));
    m.insert("externalId".into(), json!(input.external_id));
    m.insert("platformId".into(), json!("messenger"));
    m.insert("platformName".into(), json!(PLATFORM_NAME));
    m.insert("title".into(), json!(input.title));
    m.insert("initials".into(), json!(initials_of(&input.title)));
    m.insert("tone".into(), json!(tone_for(&input.external_id)));
    m.insert("subtitle".into(), json!(PLATFORM_NAME));
    m.insert("online".into(), json!(false));
    let kind = if input.kind == "group" { "group" } else { "dm" };
    m.insert("kind".into(), json!(kind));
    if kind == "group" && !input.members.is_empty() {
        m.insert("members".into(), json!(input.members));
    }
    if let Some(ts) = input.last_outbound_ts {
        if ts > 0 {
            m.insert("lastOutboundTs".into(), json!(ts));
        }
    }
    if let Some(url) = &input.avatar_url {
        if !url.is_empty() {
            m.insert("avatarUrl".into(), json!(url));
        }
    }
    m.insert("unread".into(), json!(input.unread));
    m.insert("priority".into(), json!(false));
    m.insert("archived".into(), json!(false));
    m.insert("groupLabel".into(), json!(group_label_for(input.ts, now)));
    m.insert("lastPreview".into(), json!(input.preview));
    m.insert(
        "lastAtLabel".into(),
        json!(last_at_label_for(input.ts, now)),
    );
    m.insert("sortKey".into(), json!(input.ts));
    Value::Object(m)
}

pub struct MessageInput {
    pub id: String,
    pub conversation_id: String,
    pub side: String,
    pub author_name: String,
    /// Id do autor no provider (sender LS); vazio = omitir do wire.
    /// O frontend resolve o autor por `authorId` contra
    /// `members[].id` antes de cair para o nome.
    pub author_id: String,
    pub text: String,
    pub ts: i64,
    pub status: String,
    pub reply_to: Option<Value>,
    pub attachments: Option<Vec<Value>>,
}

pub fn build_message(input: &MessageInput) -> Value {
    let status_word = match input.status.as_str() {
        "sent" => "Sent",
        "read" => "Seen",
        _ => "Delivered",
    };
    let at_label = if input.side == "out" {
        format!("{} · {}", time_label(input.ts), status_word)
    } else {
        format!("{} · {}", time_label(input.ts), PLATFORM_NAME)
    };
    let mut m = Map::new();
    m.insert("id".into(), json!(input.id));
    m.insert("conversationId".into(), json!(input.conversation_id));
    m.insert("side".into(), json!(input.side));
    m.insert("authorName".into(), json!(input.author_name));
    if !input.author_id.is_empty() {
        m.insert("authorId".into(), json!(input.author_id));
    }
    m.insert("text".into(), json!(input.text));
    m.insert("atLabel".into(), json!(at_label));
    m.insert("ts".into(), json!(input.ts));
    m.insert("status".into(), json!(input.status));
    // replyTo TEM de ser sempre objeto no contrato da app: uma string
    // solta rebenta o parseDocument (lição de crash real no IG).
    if let Some(rt) = &input.reply_to {
        if let Some(obj) = sanitize_reply_to(rt) {
            m.insert("replyTo".into(), obj);
        }
    }
    if let Some(atts) = &input.attachments {
        let normalized: Vec<Value> = atts.iter().filter_map(normalize_attachment).collect();
        if !normalized.is_empty() {
            m.insert("attachments".into(), Value::Array(normalized));
        }
    }
    Value::Object(m)
}

/// Porte de normalizeAttachment de common/normalize.mjs.
pub fn normalize_attachment(a: &Value) -> Option<Value> {
    if !a.is_object() {
        return None;
    }
    let first = |keys: &[&str]| keys.iter().filter_map(|k| get(a, k)).find(|v| !v.is_null());
    // `title` como último recurso antes do genérico: anexos XMA/link
    // trazem título (publicação) em vez de nome de ficheiro.
    let name = first(&["name", "fileName", "filename", "title"])
        .and_then(|v| js_string(Some(v)))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "anexo".to_string());
    let mime_type = first(&["mimeType", "contentType"]).and_then(|v| js_string(Some(v)));
    let size_bytes = first(&["sizeBytes", "size"]).and_then(|v| js_number(Some(v)));
    let id = first(&["id", "mediaId"]).and_then(|v| js_string(Some(v)));
    let url = get(a, "url").and_then(|v| js_string(Some(v))).or_else(|| {
        id.as_ref()
            .map(|i| format!("/media/{}", percent_encode_segment(i)))
    });
    let meta = get(a, "meta")
        .and_then(|v| js_string(Some(v)))
        .unwrap_or_else(|| {
            format_attachment_meta(mime_type.as_deref(), size_bytes.map(|n| n as i64))
        });
    let kind =
        get(a, "kind")
            .and_then(|v| js_string(Some(v)))
            .or_else(|| match mime_type.as_deref() {
                Some(m) if m.starts_with("image/") => Some("image".to_string()),
                Some(m) if m.starts_with("video/") => Some("video".to_string()),
                Some(m) if m.starts_with("audio/") => Some("audio".to_string()),
                _ => None,
            });
    let mut m = Map::new();
    m.insert("name".into(), json!(name));
    m.insert("meta".into(), json!(meta));
    if let Some(k) = kind {
        m.insert("kind".into(), json!(k));
    }
    if let Some(mt) = mime_type {
        m.insert("mimeType".into(), json!(mt));
    }
    if let Some(s) = size_bytes {
        m.insert("sizeBytes".into(), json!(s as i64));
    }
    for key in ["durationMs", "width", "height"] {
        if let Some(n) = get(a, key).and_then(|v| js_number(Some(v))) {
            m.insert(key.into(), json!(n as i64));
        }
    }
    if let Some(i) = id {
        m.insert("id".into(), json!(i));
    }
    if let Some(u) = url {
        m.insert("url".into(), json!(u));
    }
    Some(Value::Object(m))
}

/// Percent-encoding de segmento de path (encodeURIComponent).
pub fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'!'
            | b'\''
            | b'('
            | b')'
            | b'*' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Coage qualquer replyTo para o objeto do contrato da app:
/// string -> {id, author:'', text:''}; objeto -> campos escalares
/// coagidos a string (authorIsYou só se === true); resto/null -> None.
pub fn sanitize_reply_to(rt: &Value) -> Option<Value> {
    match rt {
        Value::String(s) => Some(json!({ "id": s, "author": "", "text": "" })),
        Value::Object(_) => {
            let field = |k: &str| {
                rt.get(k)
                    .and_then(|v| js_string(Some(v)))
                    .unwrap_or_default()
            };
            let mut m = Map::new();
            m.insert("id".into(), json!(field("id")));
            m.insert("author".into(), json!(field("author")));
            m.insert("text".into(), json!(field("text")));
            // `authorId` aditivo: permite à bridge re-resolver o nome
            // do autor citado quando o contacto chega depois (o host
            // pode ignorá-lo; o contrato atual não o declara).
            let reply_author_id = field("authorId");
            if !reply_author_id.is_empty() {
                m.insert("authorId".into(), json!(reply_author_id));
            }
            if rt.get("authorIsYou") == Some(&Value::Bool(true)) {
                m.insert("authorIsYou".into(), json!(true));
            }
            Some(Value::Object(m))
        }
        _ => None,
    }
}

/// Valor do cookie `name` no header colado (âncora início/`;`, fronteira
/// `=`): reutilizável p/ c_user, csrftoken etc. Vazio se ausente.
pub fn cookie_value(header: &str, name: &str) -> String {
    let needle = format!("{name}=");
    let mut from = 0usize;
    while let Some(rel) = header[from..].find(&needle) {
        let idx = from + rel;
        let before_ok = idx == 0 || header[..idx].trim_end().ends_with(';');
        if before_ok {
            let value = &header[idx + needle.len()..];
            let end = value.find(';').unwrap_or(value.len());
            return value[..end].trim().to_string();
        }
        from = idx + needle.len();
    }
    String::new()
}

/// Porte de parseMessengerCookie de normalize.mjs (Node):
/// o login web do Messenger precisa dos cookies `c_user` e `xs`.
/// JS: `/(?:^|;\s*)<nome>=/` — início da string ou após `;` + espaços.
pub struct ParsedCookie {
    pub ok: bool,
    pub missing: Vec<&'static str>,
    /// `datr` presente no jar colado. A referência mautrix exige-o
    /// além de `c_user`+`xs`, mas o login Android v1 cola só
    /// `c_user`+`xs`: regista-se a presença (doctor) SEM bloquear
    /// por ela nesta fase.
    pub datr_present: bool,
}

fn has_cookie(text: &str, name: &str) -> bool {
    let needle = format!("{name}=");
    let mut from = 0usize;
    while let Some(rel) = text[from..].find(&needle) {
        let idx = from + rel;
        if idx == 0 {
            return true;
        }
        let before = text[..idx].trim_end();
        if before.ends_with(';') {
            return true;
        }
        from = idx + needle.len();
    }
    false
}

pub fn parse_messenger_cookie(value: &str) -> ParsedCookie {
    let mut missing = Vec::new();
    if !has_cookie(value, "c_user") {
        missing.push("c_user");
    }
    if !has_cookie(value, "xs") {
        missing.push("xs");
    }
    ParsedCookie {
        ok: missing.is_empty(),
        missing,
        datr_present: has_cookie(value, "datr"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_parse_paridade_node() {
        assert!(parse_messenger_cookie("c_user=123; xs=fake").ok);
        assert!(parse_messenger_cookie("c_user=123;xs=fake").ok);
        assert!(parse_messenger_cookie("xs=fake; c_user=123").ok);
        let bad = parse_messenger_cookie("sessionid=só-isto");
        assert!(!bad.ok);
        assert_eq!(bad.missing, ["c_user", "xs"]);
        let only_user = parse_messenger_cookie("c_user=123");
        assert_eq!(only_user.missing, ["xs"]);
        // `xc_user=` não pode contar como c_user (âncora ^ ou ;)
        assert!(!parse_messenger_cookie("xc_user=1; xs=2").ok);
        assert!(parse_messenger_cookie("").missing == ["c_user", "xs"]);
        // datr regista-se mas NÃO bloqueia: c_user+xs continua ok sem datr.
        assert!(!parse_messenger_cookie("c_user=123; xs=fake").datr_present);
        assert!(parse_messenger_cookie("c_user=123; xs=fake").ok);
        let with_datr = parse_messenger_cookie("datr=abc; c_user=123; xs=fake");
        assert!(with_datr.ok && with_datr.datr_present);
        // `xdatr=` não conta como datr (âncora ^ ou ; tal como c_user/xs).
        assert!(!parse_messenger_cookie("xdatr=abc; c_user=123; xs=fake").datr_present);
    }

    #[test]
    fn golden_tone_e_iniciais() {
        // Node (common/normalize.mjs): toneFor("abc") -> h=96354 -> sky
        assert_eq!(tone_for("abc"), "sky");
        assert_eq!(tone_for(""), "peach");
        assert_eq!(initials_of("Ana Martins"), "AM");
        assert_eq!(initials_of("ana"), "AN");
        assert_eq!(initials_of("  "), "?");
        assert_eq!(initials_of(""), "?");
    }

    #[test]
    fn conversa_e_mensagem_shape() {
        let now = 1_790_000_000_000;
        let conv = build_conversation(
            &ConversationInput {
                external_id: "t1".into(),
                title: "Ana Martins".into(),
                unread: 2,
                ts: now,
                preview: "olá".into(),
                kind: "dm".into(),
                members: vec![],
                last_outbound_ts: None,
                avatar_url: None,
            },
            now,
        );
        assert_eq!(conv["id"], "com.strawberry.messenger:t1");
        assert_eq!(conv["providerId"], "com.strawberry.messenger");
        assert_eq!(conv["platformId"], "messenger");
        assert_eq!(conv["platformName"], "Messenger");
        assert_eq!(conv["initials"], "AM");
        assert_eq!(conv["unread"], 2);
        assert_eq!(conv["lastPreview"], "olá");
        assert_eq!(conv["sortKey"], now);

        let msg = build_message(&MessageInput {
            id: "t1:m1".into(),
            conversation_id: "com.strawberry.messenger:t1".into(),
            side: "in".into(),
            author_name: "Ana".into(),
            author_id: "2002".into(),
            text: "olá".into(),
            ts: now,
            status: "received".into(),
            reply_to: None,
            attachments: Some(vec![json!({ "url": "https://x/y.jpg", "mimeType": "image/jpeg" })]),
        });
        assert_eq!(msg["id"], "t1:m1");
        assert_eq!(msg["authorId"], "2002");
        assert!(msg["atLabel"].as_str().unwrap().ends_with("Messenger"));
        assert_eq!(msg["attachments"][0]["kind"], "image");
        // authorId vazio omite-se do wire (nunca string vazia).
        let sem_autor = build_message(&MessageInput {
            author_id: String::new(),
            ..MessageInput {
                id: "t1:m2".into(),
                conversation_id: "com.strawberry.messenger:t1".into(),
                side: "in".into(),
                author_name: "X".into(),
                author_id: "9".into(),
                text: "x".into(),
                ts: now,
                status: "received".into(),
                reply_to: None,
                attachments: None,
            }
        });
        assert!(sem_autor.get("authorId").is_none());
    }

    #[test]
    fn grupo_emite_members_e_opcionais_condicionais() {
        let now = 1_790_000_000_000;
        let base = ConversationInput {
            external_id: "g1".into(),
            title: "Equipa".into(),
            unread: 0,
            ts: now,
            preview: "".into(),
            kind: "group".into(),
            members: vec![json!({ "id": "2002", "name": "Ana Martins", "initials": "AM" })],
            last_outbound_ts: Some(now),
            avatar_url: Some("https://x/a.jpg".into()),
        };
        let c = build_conversation(&base, now);
        assert_eq!(c["kind"], "group");
        assert_eq!(c["members"].as_array().unwrap().len(), 1);
        assert_eq!(c["lastOutboundTs"], now);
        assert_eq!(c["avatarUrl"], "https://x/a.jpg");
        // DM nunca emite members nem avatar vazio/lastOutboundTs zero.
        let dm = build_conversation(
            &ConversationInput {
                kind: "dm".into(),
                last_outbound_ts: Some(0),
                avatar_url: Some(String::new()),
                ..ConversationInput {
                    external_id: "g1".into(),
                    title: "Equipa".into(),
                    unread: 0,
                    ts: now,
                    preview: "".into(),
                    kind: "group".into(),
                    members: vec![json!({ "id": "2002" })],
                    last_outbound_ts: None,
                    avatar_url: None,
                }
            },
            now,
        );
        assert_eq!(dm["kind"], "dm");
        assert!(dm.get("members").is_none());
        assert!(dm.get("lastOutboundTs").is_none());
        assert!(dm.get("avatarUrl").is_none());
    }

    #[test]
    fn reply_to_sempre_objeto() {
        let mut input = MessageInput {
            id: "t:m".into(),
            conversation_id: "com.strawberry.messenger:t".into(),
            side: "in".into(),
            author_name: "Ana".into(),
            author_id: "2002".into(),
            text: "x".into(),
            ts: 1,
            status: "received".into(),
            reply_to: Some(json!("t:m0")),
            attachments: None,
        };
        let m = build_message(&input);
        assert_eq!(
            m["replyTo"],
            json!({ "id": "t:m0", "author": "", "text": "" })
        );
        input.reply_to = Some(json!({ "id": 7, "author": true, "authorIsYou": true }));
        let m = build_message(&input);
        assert_eq!(m["replyTo"]["id"], "7");
        assert_eq!(m["replyTo"]["author"], "true");
        assert_eq!(m["replyTo"]["authorIsYou"], true);
        // authorId do citado é preservado (aditivo); vazio some.
        input.reply_to = Some(json!({ "id": "t:m0", "author": "Bruno", "authorId": "2003" }));
        let m = build_message(&input);
        assert_eq!(m["replyTo"]["authorId"], "2003");
        input.reply_to = Some(json!({ "id": 7, "author": "", "authorId": "" }));
        let m = build_message(&input);
        assert!(m["replyTo"].get("authorId").is_none());
        input.reply_to = Some(json!(42));
        assert!(build_message(&input).get("replyTo").is_none());
        input.reply_to = Some(Value::Null);
        assert!(build_message(&input).get("replyTo").is_none());
    }

    #[test]
    fn cookie_value_extrai_com_ancora() {
        assert_eq!(cookie_value("c_user=123; xs=abc", "c_user"), "123");
        assert_eq!(cookie_value("xs=abc; c_user=456", "c_user"), "456");
        assert_eq!(cookie_value("xc_user=9; xs=1", "c_user"), "");
        assert_eq!(cookie_value("c_user=; xs=1", "c_user"), "");
    }

    #[test]
    fn anexo_titulo_e_video() {
        // Sem name/filename: o título (posts/links) nomeia o anexo em
        // vez do genérico "anexo"; mime de vídeo deriva kind "video".
        let a = normalize_attachment(&json!({
            "url": "https://x/clip.mp4", "mimeType": "video/mp4", "title": "Clipe"
        }))
        .expect("anexo");
        assert_eq!(a["name"], "Clipe");
        assert_eq!(a["kind"], "video");
        // Sem nada: mantém o genérico histórico.
        let b = normalize_attachment(&json!({ "url": "https://x/f.bin" })).expect("anexo");
        assert_eq!(b["name"], "anexo");
    }

    #[test]
    fn ts_ms_unidades() {
        assert_eq!(ts_ms(Some(&json!("1790000001000000")), 0), 1_790_000_001_000);
        assert_eq!(ts_ms(Some(&json!(1_790_000_001_000i64)), 0), 1_790_000_001_000);
        assert_eq!(ts_ms(None, 42), 42);
        assert_eq!(ts_ms(Some(&json!("abc")), 7), 7);
    }
}
