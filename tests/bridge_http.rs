// Teste de integração HTTP contra um mock GraphQL LS local.
// Fluxo: caps novas -> cookie mau 400 -> cookie bom logged_in ->
// conversations 1 DM unread 1 -> messages 1 texto -> send delivered
// (mock regista task 46) -> read (task 21, unread 0) -> edit/react
// 501 -> media/rota 404 -> logout (sentinela fica, cookie apaga).
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                    }
                    Err(_) => out.push(bytes[i]),
                }
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct Req {
    method: String,
    path: String,
    cookie: String,
    body: String,
}

fn read_request(stream: &mut TcpStream) -> Option<Req> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = p + 4;
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("").to_string();
    let mut fp = first.split_whitespace();
    let method = fp.next().unwrap_or("").to_string();
    let path = fp.next().unwrap_or("").to_string();
    let mut cookie = String::new();
    let mut content_length: usize = 0;
    for line in lines {
        if let Some(i) = line.find(':') {
            let key = line[..i].trim().to_ascii_lowercase();
            let val = line[i + 1..].trim().to_string();
            if key == "cookie" {
                cookie = val;
            } else if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    Some(Req {
        method,
        path,
        cookie,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let head = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

// Página autenticada sintética com as fontes CANÓNICAS à frente das
// históricas erradas: USER_ID não-zero, DTSGInitData (não InitialData),
// MqttWebDeviceID.clientID (não deviceId), versão pelo preloader
// adp_LSPlatformGraphQLLightspeedRequest* (não schemaVersion:111) e
// canais mailbox/contact/e2ee como strings em LSPlatformMessengerSyncParams.
const TOKENS_HTML: &str = r##"<html><head><script>{"LSD",[],{"token":"lsd123"}}</script><script>{"USER_ID":"123"}</script><script>DTSGInitialData",[],{"token":"dtsgWRONG"}</script><script>DTSGInitData",[],{"token":"dtsg123"}</script><script>{"deviceId":"devWRONG"}</script><script>MqttWebDeviceID",[],{"clientID":"devCANON"}</script><script>adp_LSPlatformGraphQLLightspeedRequestMOCK {"variables":{"requestPayload":"{\"database\":1,\"version\":987654321}"}}</script><script>{"schemaVersion":111}</script><script>"LSPlatformMessengerSyncParams",[],{"mailbox":"{\"locale\":\"en_US\",\"canal\":\"mb\"}","contact":"{\"locale\":\"en_US\",\"canal\":\"ct\"}","e2ee":"ee-str"}</script></head><body>ok</body></html>"##;

fn call(name: &str, args: Vec<Value>) -> Value {
    let mut v = vec![json!(5), json!(name)];
    v.extend(args);
    Value::Array(v)
}

fn args_with(len: usize, sets: &[(usize, Value)]) -> Vec<Value> {
    let mut a: Vec<Value> = vec![Value::Null; len];
    for (i, v) in sets {
        a[*i] = v.clone();
    }
    a
}

fn cursor_call(db: i64, current: &str, next: &str) -> Value {
    // SendSyncParams=true (idx 6) + SyncChannel=db (idx 9): a continuação
    // (type 2) tem de reenviar sync_params como string do canal.
    call(
        "LSExecuteFirstBlockForSyncTransactionV4",
        args_with(
            10,
            &[
                (0, json!(db)),
                (2, json!(current)),
                (3, json!(next)),
                (6, json!(true)),
                (9, json!(db)),
            ],
        ),
    )
}

fn publish(step: Value) -> String {
    let payload_obj = json!({ "name": "mock", "step": step });
    let deps = json!([
        { "name": "LSDeleteThenInsertThread", "value": { "__dr": "LSDeleteThenInsertThread" } },
        { "name": "LSInsertMessage", "value": { "__dr": "LSInsertMessage" } },
        { "name": "LSDeleteThenInsertContact", "value": { "__dr": "LSDeleteThenInsertContact" } },
        { "name": "LSVerifyContactRowExists", "value": { "__dr": "LSVerifyContactRowExists" } },
        { "name": "LSAddParticipantIdToGroupThread", "value": { "__dr": "LSAddParticipantIdToGroupThread" } },
        { "name": "LSExecuteFirstBlockForSyncTransactionV4", "value": { "__dr": "LSExecuteFirstBlockForSyncTransactionV4" } }
    ]);
    json!({
        "data": { "viewer": { "lightspeed_web_request": {
            "target": "t",
            "payload": payload_obj.to_string(),
            "dependencies": deps
        } } }
    })
    .to_string()
}

fn db1_full_step() -> Value {
    let thread = call(
        "LSDeleteThenInsertThread",
        args_with(
            90,
            &[
                (0, json!(1790000001000i64)),
                (1, json!(1790000000000i64)),
                (2, json!("Olá do Messenger")),
                (3, json!("Ana Martins")),
                (7, json!(1001)),
                (18, json!(2002)),
                (89, json!(1)),
            ],
        ),
    );
    let verify = call(
        "LSVerifyContactRowExists",
        args_with(14, &[(0, json!(1000)), (3, json!("Marta Silva")), (13, json!(true))]),
    );
    let contact = call(
        "LSDeleteThenInsertContact",
        args_with(10, &[(0, json!(2002)), (9, json!("Ana Martins"))]),
    );
    let part = call(
        "LSAddParticipantIdToGroupThread",
        args_with(7, &[(0, json!(1001)), (1, json!(2002))]),
    );
    let msg = call(
        "LSInsertMessage",
        args_with(
            32,
            &[
                (0, json!("Olá do Messenger")),
                (3, json!(1001)),
                (5, json!(1790000001000i64)),
                (8, json!("m1")),
                (10, json!(2002)),
            ],
        ),
    );
    json!([1, thread, verify, contact, part, msg, cursor_call(1, "", "cursor-db1-next")])
}

fn parse_form(body: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut it = pair.splitn(2, '=');
        let k = pct_decode(it.next().unwrap_or(""));
        let v = pct_decode(it.next().unwrap_or(""));
        out.insert(k, v);
    }
    out
}

fn start_mock() -> (u16, Arc<Mutex<Vec<String>>>) {
    let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent2 = Arc::clone(&sent);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let sent = Arc::clone(&sent2);
            std::thread::spawn(move || {
                let Some(req) = read_request(&mut stream) else {
                    return;
                };
                if req.method == "GET" && req.path.starts_with("/messages/") {
                    if req.cookie.contains("c_user=123") {
                        respond(&mut stream, 200, TOKENS_HTML);
                    } else {
                        respond(&mut stream, 401, "{}");
                    }
                    return;
                }
                if req.method == "POST"
                    && (req.path.starts_with("/api/graphql"))
                {
                    let form = parse_form(&req.body);
                    let variables: Value = serde_json::from_str(form.get("variables").map(|s| s.as_str()).unwrap_or("{}"))
                        .unwrap_or(Value::Null);
                    let req_type = variables.get("requestType").and_then(|v| v.as_i64()).unwrap_or(0);
                    let payload_str = variables
                        .get("requestPayload")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let dtsg_sent = form.get("fb_dtsg").cloned().unwrap_or_default();
                    let device_sent = variables
                        .get("deviceId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    sent.lock().unwrap().push(format!(
                        "type={req_type} dtsg={dtsg_sent} device={device_sent} {payload_str}"
                    ));
                    let payload: Value = serde_json::from_str(&payload_str).unwrap_or(Value::Null);
                    let body = handle_ls(req_type, &payload);
                    respond(&mut stream, 200, &body);
                    return;
                }
                respond(&mut stream, 404, "{}");
            });
        }
    });
    (port, sent)
}

fn handle_ls(req_type: i64, payload: &Value) -> String {
    match req_type {
        1 | 2 => {
            let db = payload.get("database").and_then(|v| v.as_i64()).unwrap_or(1);
            let last = payload
                .get("last_applied_cursor")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if req_type == 2 {
                // Delta vazio: só cursor (next == current -> o loop pára).
                let next = if last.is_empty() { format!("cursor-{db}-next") } else { last.clone() };
                return publish(json!([1, cursor_call(db, &last, &next)]));
            }
            if db == 1 {
                let mut step = db1_full_step().as_array().cloned().unwrap_or_default();
                let _ = &mut step;
                publish(Value::Array(step))
            } else {
                publish(json!([1, cursor_call(db, "", &format!("cursor-{db}-next"))]))
            }
        }
        3 => {
            let tasks = payload.get("tasks").and_then(|t| t.as_array()).cloned().unwrap_or_default();
            for task in &tasks {
                let label = task.get("label").and_then(|l| l.as_str()).unwrap_or("");
                if label == "228" {
                    let inner: Value = serde_json::from_str(task.get("payload").and_then(|p| p.as_str()).unwrap_or("{}"))
                        .unwrap_or(Value::Null);
                    let tk = inner.get("thread_key").and_then(|v| v.as_i64()).unwrap_or(1001);
                    let msg = call(
                        "LSInsertMessage",
                        args_with(
                            32,
                            &[
                                (0, json!("Olá do Messenger")),
                                (3, json!(tk)),
                                (5, json!(1790000001000i64)),
                                (8, json!("m1")),
                                (10, json!(2002)),
                            ],
                        ),
                    );
                    return publish(json!([1, msg]));
                }
            }
            publish(json!([1]))
        }
        _ => publish(json!([1])),
    }
}

fn http(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return (0, String::new());
    };
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(b) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    req.push_str("\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap_or(0);
    let status: u16 = raw
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn bridge_http_fluxo_ls_completo() {
    let (mock_port, sent) = start_mock();
    let port = free_port();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let session = std::env::temp_dir()
        .join(format!(
            "strawberry-msgr-http-test-{}-{unique}",
            std::process::id()
        ))
        .join("session");
    let child = Command::new(env!("CARGO_BIN_EXE_server"))
        .env("PORT", port.to_string())
        .env(
            "MESSENGER_API_BASE",
            format!("http://127.0.0.1:{mock_port}"),
        )
        .env("MESSENGER_SESSION_DIR", &session)
        .env("MESSENGER_POLL_MS", "0")
        .env_remove("STRAWBERRY_TRANSPORT")
        .env_remove("STRAWBERRY_BRIDGE_TOKEN")
        .env_remove("STRAWBERRY_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server");
    let _guard = Guard(child);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, body) = http(port, "GET", "/health", None);
        if status == 200 && body.contains("\"ok\":true") {
            break;
        }
        assert!(Instant::now() < deadline, "health não respondeu");
        std::thread::sleep(Duration::from_millis(150));
    }

    let (status, body) = http(port, "GET", "/capabilities", None);
    assert_eq!(status, 200);
    let caps: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(caps["capabilities"], json!(["sendText", "readReceipts"]));
    assert_eq!(caps["protocol"], "bridge/1.7");

    let (status, body) = http(port, "GET", "/auth/status", None);
    assert_eq!(status, 200);
    assert!(body.contains("\"state\":\"logged_out\""), "{body}");

    let (status, body) = http(
        port,
        "POST",
        "/auth/cookie",
        Some(r#"{"value":"sessionid=só-isto"}"#),
    );
    assert_eq!(status, 400, "cookie mau: {body}");
    assert!(body.contains("faltam c_user, xs"), "{body}");
    assert!(!session.join("cookie.txt").exists());

    let (status, body) = http(
        port,
        "POST",
        "/auth/cookie",
        Some(r#"{"value":"c_user=123; xs=fake"}"#),
    );
    assert_eq!(status, 200, "login: {body}");
    assert!(body.contains("\"state\":\"logged_in\""), "{body}");
    assert!(
        session.join("cookie.txt").exists(),
        "cookie só na pasta de sessão da bridge"
    );

    // Conversations: 1 DM 'Ana Martins', unread 1 (sync LS do mock).
    let (status, convs) = http(port, "GET", "/conversations", None);
    assert_eq!(status, 200, "conversations: {convs}");
    let convs_v: Value = serde_json::from_str(&convs).unwrap();
    let arr = convs_v.as_array().expect("array de conversas");
    assert_eq!(
        arr.len(),
        1,
        "conversations: {convs} sent={:?}",
        sent.lock().unwrap()
    );
    assert_eq!(arr[0]["title"], "Ana Martins");
    assert_eq!(arr[0]["kind"], "dm");
    assert_eq!(arr[0]["unread"], 1, "unread 1: {convs}");

    // Forma do pedido de sync: versão do preloader
    // (987654321, não schemaVersion 111 nem 0), sem failure_count,
    // db1 inicial COM a string mailbox no sync_params (confirmado live
    // pelo doctor: sem ela → field_exception), db2 inicial com a string
    // contact, continuação db1 com a string mailbox via flag/canal do
    // bloco V4. dtsg/deviceId saem das fontes canónicas do mock.
    {
        let sent_snapshot = sent.lock().unwrap().clone();
        let joined = sent_snapshot.join("\n");
        assert!(joined.contains("dtsg=dtsg123"), "fb_dtsg canónico: {joined}");
        assert!(!joined.contains("dtsgWRONG"), "fb_dtsg histórico não usado: {joined}");
        assert!(joined.contains("device=devCANON"), "deviceId canónico: {joined}");
        assert!(!joined.contains("devWRONG"), "deviceId genérico não usado: {joined}");
        let sync_payloads: Vec<(i64, Value)> = sent_snapshot
            .iter()
            .filter_map(|line| {
                let req_type: i64 = line
                    .strip_prefix("type=")? 
                    .split(' ')
                    .next()?
                    .parse()
                    .ok()?;
                if req_type != 1 && req_type != 2 {
                    return None;
                }
                let start = line.find('{')?;
                let payload: Value = serde_json::from_str(&line[start..]).ok()?;
                Some((req_type, payload))
            })
            .collect();
        assert!(sync_payloads.len() >= 4, "syncs registados: {sync_payloads:?}");
        for (_, p) in &sync_payloads {
            assert_eq!(p["version"], 987654321, "versão do preloader: {p}");
            assert_eq!(p["epoch_id"], 0);
            assert!(p.get("failure_count").is_none(), "sem failure_count: {p}");
            if let Some(sp) = p.get("sync_params") {
                assert!(sp.is_string(), "sync_params sempre string: {p}");
            }
        }
        let first_db1 = sync_payloads
            .iter()
            .find(|(_, p)| p["database"] == 1)
            .expect("db1 presente");
        assert_eq!(
            first_db1.1["sync_params"].as_str().unwrap_or_default().contains("\"canal\":\"mb\""),
            true,
            "db1 inicial com mailbox (live): {}",
            first_db1.1
        );
        assert!(first_db1.1["sync_params"].is_string());
        let db2_first = sync_payloads
            .iter()
            .find(|(_, p)| p["database"] == 2)
            .expect("db2 presente");
        assert_eq!(
            db2_first.1["sync_params"].as_str().unwrap_or_default().contains("\"canal\":\"ct\""),
            true,
            "db2 inicial com contact: {}",
            db2_first.1
        );
        let db1_cont = sync_payloads
            .iter()
            .find(|(t, p)| *t == 2 && p["database"] == 1)
            .expect("continuação db1 presente");
        assert_eq!(
            db1_cont.1["sync_params"].as_str().unwrap_or_default().contains("\"canal\":\"mb\""),
            true,
            "continuação db1 com mailbox via bloco: {}",
            db1_cont.1
        );
    }

    // Messages: 1 texto do mock.
    let (status, msgs) = http(
        port,
        "GET",
        "/conversations/com.strawberry.messenger%3A1001/messages",
        None,
    );
    assert_eq!(status, 200, "messages: {msgs}");
    let msgs_v: Value = serde_json::from_str(&msgs).unwrap();
    let marr = msgs_v.as_array().expect("array de mensagens");
    assert_eq!(marr.len(), 1, "messages: {msgs}");
    assert_eq!(marr[0]["text"], "Olá do Messenger");
    assert_eq!(marr[0]["side"], "in");

    // Send: 200 delivered; mock regista task 46 com texto e otid.
    let (status, body) = http(
        port,
        "POST",
        "/messages/send",
        Some(r#"{"conversationId":"com.strawberry.messenger:1001","text":"Olá, tudo bem?"}"#),
    );
    assert_eq!(status, 200, "send: {body}");
    assert!(body.contains("\"status\":\"delivered\""), "send: {body}");
    {
        let log = sent.lock().unwrap().join("\n");
        assert!(log.contains("\"label\":\"46\""), "task 46 no mock: {log}");
        assert!(log.contains("\"version_id\":\"987654321\""), "version_id do preloader: {log}");
        assert!(log.contains("Olá, tudo bem?"), "texto no mock: {log}");
        assert!(log.contains("otid"), "otid no mock: {log}");
    }

    // Read: 200; mock regista task 21 com o watermark; unread zera.
    let (status, body) = http(
        port,
        "POST",
        "/messages/read",
        Some(r#"{"conversationId":"com.strawberry.messenger:1001","messageIds":["1001:m1"]}"#),
    );
    assert_eq!(status, 200, "read: {body}");
    {
        let log = sent.lock().unwrap().join("\n");
        assert!(log.contains("\"label\":\"21\""), "task 21 no mock: {log}");
        assert!(log.contains("1790000001000"), "watermark no mock: {log}");
    }
    let (status, convs) = http(port, "GET", "/conversations", None);
    assert_eq!(status, 200);
    let convs_v: Value = serde_json::from_str(&convs).unwrap();
    assert_eq!(convs_v.as_array().unwrap()[0]["unread"], 0, "unread 0 após read: {convs}");

    // Edit/react continuam 501 honesto.
    let (status, _) = http(
        port,
        "POST",
        "/messages/edit",
        Some(r#"{"conversationId":"com.strawberry.messenger:1001","messageId":"m","text":"y"}"#),
    );
    assert_eq!(status, 501, "edit 501");
    let (status, _) = http(
        port,
        "POST",
        "/messages/react",
        Some(r#"{"conversationId":"com.strawberry.messenger:1001","messageId":"m","emoji":"👍"}"#),
    );
    assert_eq!(status, 501, "react 501");

    let (status, _) = http(port, "GET", "/media/abc", None);
    assert_eq!(status, 404, "media 404");
    let (status, _) = http(port, "GET", "/nao-existe", None);
    assert_eq!(status, 404);

    // Sentinela: o logout só apaga cookie.txt (+tmps dele), nada mais.
    std::fs::write(session.join("sentinel.txt"), "fica").unwrap();

    let (status, _) = http(port, "POST", "/auth/logout", Some("{}"));
    assert_eq!(status, 200);
    let (status, body) = http(port, "GET", "/auth/status", None);
    assert_eq!(status, 200);
    assert!(body.contains("\"state\":\"logged_out\""), "{body}");
    assert!(
        !session.join("cookie.txt").exists(),
        "logout apaga cookie.txt (só esse ficheiro)"
    );
    assert!(
        session.join("sentinel.txt").exists(),
        "logout NÃO apaga outros ficheiros da pasta de sessão"
    );
    let (status, convs) = http(port, "GET", "/conversations", None);
    assert_eq!(status, 200);
    assert_eq!(convs.trim(), "[]", "sem cookie não há conversas: {convs}");
}
