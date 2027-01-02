// Teste de integração stdio (NDJSON) contra mock GraphQL LS local:
// health/capabilities/authStatus/conversations/messages/send/read
// correlacionados por id, sessão restaurada de cookie.txt, e saída
// limpa no EOF do stdin.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn send_line(stdin: &mut ChildStdin, line: &str) {
    stdin.write_all(line.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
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
                    Ok(b) => out.push(b),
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
    // SendSyncParams=true (idx 6) + SyncChannel=db (idx 9), como no mock HTTP.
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
        out.insert(
            pct_decode(it.next().unwrap_or("")),
            pct_decode(it.next().unwrap_or("")),
        );
    }
    out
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

fn start_mock() -> (u16, Arc<Mutex<Vec<String>>>) {
    let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent_thread = Arc::clone(&sent);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let sent_conn = Arc::clone(&sent_thread);
            std::thread::spawn(move || {
                // Lê headers + body (Content-Length).
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 8192];
                let header_end = loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break p + 4;
                            }
                        }
                        Err(_) => return,
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut ina = head.lines();
                let first = ina.next().unwrap_or("").to_string();
                let mut fp = first.split_whitespace();
                let method = fp.next().unwrap_or("").to_string();
                let path = fp.next().unwrap_or("").to_string();
                let mut content_length: usize = 0;
                for line in ina {
                    if let Some(i) = line.find(':') {
                        if line[..i].trim().eq_ignore_ascii_case("content-length") {
                            content_length = line[i + 1..].trim().parse().unwrap_or(0);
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
                let body_s = String::from_utf8_lossy(&body).into_owned();

                if method == "GET" && path.starts_with("/messages/") {
                    // Página autenticada sintética canónica (igual ao mock
                    // HTTP): USER_ID não-zero, DTSGInitData, MqttWebDeviceID,
                    // versão do preloader e canais mailbox/contact/e2ee.
                    respond(&mut stream, 200, r##"<html><head><script>{"LSD",[],{"token":"lsd123"}}</script><script>{"USER_ID":"123"}</script><script>DTSGInitialData",[],{"token":"dtsgWRONG"}</script><script>DTSGInitData",[],{"token":"dtsg123"}</script><script>{"deviceId":"devWRONG"}</script><script>MqttWebDeviceID",[],{"clientID":"devCANON"}</script><script>adp_LSPlatformGraphQLLightspeedRequestMOCK {"variables":{"requestPayload":"{\"database\":1,\"version\":987654321}"}}</script><script>{"schemaVersion":111}</script><script>"LSPlatformMessengerSyncParams",[],{"mailbox":"{\"locale\":\"en_US\",\"canal\":\"mb\"}","contact":"{\"locale\":\"en_US\",\"canal\":\"ct\"}","e2ee":"ee-str"}</script></head><body>ok</body></html>"##);
                } else if method == "POST" && path.starts_with("/api/graphql") {
                    let form = parse_form(&body_s);
                    let variables: Value = serde_json::from_str(
                        form.get("variables").map(|s| s.as_str()).unwrap_or("{}"),
                    )
                    .unwrap_or(Value::Null);
                    let req_type = variables
                        .get("requestType")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let payload: Value = serde_json::from_str(
                        variables
                            .get("requestPayload")
                            .and_then(|v| v.as_str())
                            .unwrap_or("{}"),
                    )
                    .unwrap_or(Value::Null);
                    sent_conn
                        .lock()
                        .unwrap()
                        .push(format!("type={req_type} {payload}"));
                    let out = match req_type {
                        1 => {
                            let db = payload.get("database").and_then(|v| v.as_i64()).unwrap_or(1);
                            if db == 1 {
                                publish(db1_full_step())
                            } else {
                                publish(json!([1, cursor_call(db, "", &format!("cursor-{db}-next"))]))
                            }
                        }
                        2 => {
                            let db = payload.get("database").and_then(|v| v.as_i64()).unwrap_or(1);
                            let last = payload
                                .get("last_applied_cursor")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let next = if last.is_empty() {
                                format!("cursor-{db}-next")
                            } else {
                                last.clone()
                            };
                            publish(json!([1, cursor_call(db, &last, &next)]))
                        }
                        _ => publish(json!([1])),
                    };
                    respond(&mut stream, 200, &out);
                } else {
                    respond(&mut stream, 404, "{}");
                }
            });
        }
    });
    (port, sent)
}

#[test]
fn bridge_stdio_fluxo_ls_e_eof() {
    let (mock_port, sent) = start_mock();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let session = std::env::temp_dir()
        .join(format!(
            "strawberry-msgr-stdio-test-{}-{unique}",
            std::process::id()
        ))
        .join("session");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("cookie.txt"), "c_user=123; xs=fake").unwrap();

    let mut child: Child = Command::new(env!("CARGO_BIN_EXE_server"))
        .env("STRAWBERRY_TRANSPORT", "stdio")
        .env("MESSENGER_API_BASE", format!("http://127.0.0.1:{mock_port}"))
        .env("MESSENGER_SESSION_DIR", &session)
        .env("MESSENGER_POLL_MS", "0")
        .env_remove("STRAWBERRY_SESSION_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server stdio");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Sequencial (1 pedido de cada vez): o stdio despacha thread-por-linha,
    // e conversations/messages/send precisam do sync anterior concluído.
    let mut by_id: Vec<Value> = Vec::new();
    let lines = [
        r#"{"id":1,"method":"health","params":{}}"#,
        r#"{"id":2,"method":"capabilities","params":{}}"#,
        r#"{"id":3,"method":"authStatus","params":{}}"#,
        r#"{"id":4,"method":"conversations","params":{}}"#,
        r#"{"id":5,"method":"messages","params":{"conversationId":"com.strawberry.messenger:1001"}}"#,
        r#"{"id":6,"method":"send","params":{"conversationId":"com.strawberry.messenger:1001","text":"Olá, tudo bem?"}}"#,
        r#"{"id":7,"method":"read","params":{"conversationId":"com.strawberry.messenger:1001","messageIds":["1001:m1"]}}"#,
    ];
    for (idx, line) in lines.iter().enumerate() {
        let want = (idx + 1) as u64;
        send_line(&mut stdin, line);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if by_id.iter().any(|v| v["id"].as_u64() == Some(want)) {
                break;
            }
            assert!(Instant::now() < deadline, "resposta id={want} não chegou; recebidas: {by_id:?}");
            let Ok(l) = rx.recv_timeout(Duration::from_millis(500)) else {
                continue;
            };
            if let Ok(v) = serde_json::from_str::<Value>(&l) {
                if v.get("id").is_some() {
                    by_id.push(v);
                }
            }
        }
    }

    let find = |id: u64| {
        by_id
            .iter()
            .find(|v| v["id"].as_u64() == Some(id))
            .cloned()
            .unwrap_or_else(|| panic!("resposta id={id} em falta; recebidas: {by_id:?}"))
    };
    assert_eq!(find(1)["result"]["ok"], true, "health correlacionado");
    let caps = find(2);
    assert_eq!(caps["result"]["protocol"], "bridge/1.7", "capabilities: {caps}");
    assert_eq!(
        caps["result"]["capabilities"],
        json!(["sendText", "readReceipts"]),
        "capacidades LS: {caps}"
    );
    let auth = find(3);
    assert_eq!(
        auth["result"]["state"], "logged_in",
        "cookie restaurado da sessão: {auth}"
    );
    let convs = find(4);
    let carr = convs["result"].as_array().expect("conversations array");
    assert_eq!(carr.len(), 1, "conversations: {convs}");
    assert_eq!(carr[0]["title"], "Ana Martins");
    assert_eq!(carr[0]["unread"], 1, "unread 1: {convs}");
    // db1 inicial COM sync_params mailbox (confirmado live pelo doctor)
    // e db2 inicial com contact, sempre como string e sem failure_count.
    {
        let snapshot = sent.lock().unwrap().clone();
        let syncs: Vec<Value> = snapshot
            .iter()
            .filter_map(|line| {
                let rest = line.strip_prefix("type=1 ").or_else(|| line.strip_prefix("type=2 "))?;
                serde_json::from_str(rest).ok()
            })
            .collect();
        let first_db1 = syncs
            .iter()
            .find(|p| p["database"] == 1)
            .expect("sync db1 registado no mock");
        assert_eq!(
            first_db1["sync_params"].as_str().unwrap_or_default().contains("\"canal\":\"mb\""),
            true,
            "db1 inicial com mailbox: {first_db1}"
        );
        assert!(first_db1["sync_params"].is_string());
        assert!(first_db1.get("failure_count").is_none(), "sem failure_count: {first_db1}");
        let first_db2 = syncs
            .iter()
            .find(|p| p["database"] == 2)
            .expect("sync db2 registado no mock");
        assert_eq!(
            first_db2["sync_params"].as_str().unwrap_or_default().contains("\"canal\":\"ct\""),
            true,
            "db2 inicial com contact: {first_db2}"
        );
    }
    let msgs = find(5);
    let marr = msgs["result"].as_array().expect("messages array");
    assert_eq!(marr.len(), 1, "messages: {msgs}");
    assert_eq!(marr[0]["text"], "Olá do Messenger");
    let sent = find(6);
    assert_eq!(sent["result"]["status"], "delivered", "send delivered: {sent}");
    assert!(
        sent["result"]["id"].as_str().unwrap_or("").starts_with("1001:out-"),
        "send id out-: {sent}"
    );
    let read = find(7);
    assert_eq!(read["result"]["ok"], true, "read ok: {read}");

    // EOF no stdin => o processo sai sozinho (sem órfãos).
    drop(stdin);
    let exit_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait().unwrap() {
            Some(_status) => break,
            None => {
                assert!(Instant::now() < exit_deadline, "processo não saiu após EOF");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}
