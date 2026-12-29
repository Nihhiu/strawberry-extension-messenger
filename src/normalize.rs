// Porte puro de normalize.mjs + common/normalize.mjs (Node) para Rust.
// Funções puras sobre JSON; o cliente de rede vive isolado em
// messenger.rs. Semântica JS replicada de propósito (nullish `??`,
// Number(...), trim, nomes inválidos).
use serde_json::{json, Map, Value};

pub const PROVIDER_ID: &str = "com.strawberry.messenger";
pub const PLATFORM_NAME: &str = "Messenger";
// Spike: nenhuma capacidade declarada até o upstream estar validado.
// (O manifesto na app declara sendText — a divergência é intencional e
//  visível no validador; ver README. Só vira ["sendText"] na Fase 4.)
pub const CAPABILITIES: [&str; 0] = [];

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
/// Limiar 1e14 (≠ 1e11 do Instagram): ms atuais (~1,79e12) também passam
/// 1e11 e seriam divididos por engano. Qual a unidade real só as fixtures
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
    m.insert("kind".into(), json!("dm"));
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
    m.insert("text".into(), json!(input.text));
    m.insert("atLabel".into(), json!(at_label));
    m.insert("ts".into(), json!(input.ts));
    m.insert("status".into(), json!(input.status));
    if let Some(rt) = &input.reply_to {
        if !rt.is_null() {
            m.insert("replyTo".into(), rt.clone());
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
    let name = first(&["name", "fileName", "filename"])
        .and_then(|v| js_string(Some(v)))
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

/// Porte de parseMessengerCookie de normalize.mjs (Node):
/// o login web do Messenger precisa dos cookies `c_user` e `xs`.
/// JS: `/(?:^|;\s*)<nome>=/` — início da string ou após `;` + espaços.
pub struct ParsedCookie {
    pub ok: bool,
    pub missing: Vec<&'static str>,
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
            text: "olá".into(),
            ts: now,
            status: "received".into(),
            reply_to: None,
            attachments: Some(vec![json!({ "url": "https://x/y.jpg", "mimeType": "image/jpeg" })]),
        });
        assert_eq!(msg["id"], "t1:m1");
        assert!(msg["atLabel"].as_str().unwrap().ends_with("Messenger"));
        assert_eq!(msg["attachments"][0]["kind"], "image");
    }

    #[test]
    fn ts_ms_unidades() {
        assert_eq!(ts_ms(Some(&json!("1790000001000000")), 0), 1_790_000_001_000);
        assert_eq!(ts_ms(Some(&json!(1_790_000_001_000i64)), 0), 1_790_000_001_000);
        assert_eq!(ts_ms(None, 42), 42);
        assert_eq!(ts_ms(Some(&json!("abc")), 7), 7);
    }
}
