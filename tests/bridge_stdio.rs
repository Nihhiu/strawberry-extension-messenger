// Teste de integração stdio (NDJSON): health/capabilities/authStatus/
// conversations/messages/send correlacionados por id, sessão restaurada
// de cookie.txt, 501 honesto no send, e saída limpa no EOF do stdin.
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn send_line(stdin: &mut ChildStdin, line: &str) {
    stdin.write_all(line.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
}

#[test]
fn bridge_stdio_paridade_e_eof() {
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

    send_line(&mut stdin, r#"{"id":1,"method":"health","params":{}}"#);
    send_line(&mut stdin, r#"{"id":2,"method":"capabilities","params":{}}"#);
    send_line(&mut stdin, r#"{"id":3,"method":"authStatus","params":{}}"#);
    send_line(&mut stdin, r#"{"id":4,"method":"conversations","params":{}}"#);
    send_line(
        &mut stdin,
        r#"{"id":5,"method":"messages","params":{"conversationId":"x"}}"#,
    );
    send_line(
        &mut stdin,
        r#"{"id":6,"method":"send","params":{"conversationId":"x","text":"olá"}}"#,
    );

    let mut by_id: Vec<serde_json::Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while by_id.len() < 6 && Instant::now() < deadline {
        let remaining = deadline - Instant::now();
        let Ok(line) = rx.recv_timeout(remaining.min(Duration::from_millis(500))) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if v.get("id").is_some() {
            by_id.push(v);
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
        serde_json::json!([]),
        "spike declara zero capacidades: {caps}"
    );
    let auth = find(3);
    assert_eq!(
        auth["result"]["state"], "logged_in",
        "cookie restaurado da sessão: {auth}"
    );
    assert_eq!(find(4)["result"], serde_json::json!([]), "conversations []");
    assert_eq!(find(5)["result"], serde_json::json!([]), "messages []");
    let sent = find(6);
    assert_eq!(sent["error"]["code"], 501, "send 501 honesto: {sent}");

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
