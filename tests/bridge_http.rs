// Teste de integração HTTP contra uma base FALSA (mock local).
// Porte do test.mjs do Node: fluxo de cookie (formato, persistência,
// logout), [] honesto sem upstream, e 501 honesto no envio.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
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
    let first = lines.next().unwrap_or("");
    let mut fp = first.split_whitespace();
    let method = fp.next().unwrap_or("").to_string();
    let path = fp.next().unwrap_or("").to_string();
    let mut cookie = String::new();
    for line in lines {
        if let Some(i) = line.find(':') {
            if line[..i].trim().eq_ignore_ascii_case("cookie") {
                cookie = line[i + 1..].trim().to_string();
            }
        }
    }
    Some((method, path, cookie))
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let head = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn start_mock() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            std::thread::spawn(move || {
                let Some((_method, _path, cookie)) = read_request(&mut stream) else {
                    return;
                };
                if cookie.contains("c_user=123") {
                    respond(&mut stream, 200, "<html>ok</html>");
                } else {
                    respond(&mut stream, 401, "{}");
                }
            });
        }
    });
    port
}

fn http(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return (0, String::new());
    };
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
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
fn bridge_http_paridade_spike_node() {
    let mock_port = start_mock();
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

    // spike: zero capacidades declaradas até validar o upstream
    let (status, body) = http(port, "GET", "/capabilities", None);
    assert_eq!(status, 200);
    let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(caps["capabilities"], serde_json::json!([]));
    assert_eq!(caps["protocol"], "bridge/1.7");

    let (status, body) = http(port, "GET", "/auth/status", None);
    assert_eq!(status, 200);
    assert!(body.contains("\"state\":\"logged_out\""), "{body}");

    // cookie sem c_user/xs é rejeitado com explicação (400)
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

    // spike: sem upstream, sem conversas fingidas
    let (status, convs) = http(port, "GET", "/conversations", None);
    assert_eq!(status, 200);
    assert_eq!(convs.trim(), "[]");
    let (status, msgs) = http(port, "GET", "/conversations/qualquer/messages", None);
    assert_eq!(status, 200);
    assert_eq!(msgs.trim(), "[]");

    // envio devolve 501 honesto no spike
    let (status, _) = http(
        port,
        "POST",
        "/messages/send",
        Some(r#"{"conversationId":"x","text":"olá"}"#),
    );
    assert_eq!(status, 501, "send honesto 501");
    let (status, _) = http(
        port,
        "POST",
        "/messages/edit",
        Some(r#"{"conversationId":"x","messageId":"m","text":"y"}"#),
    );
    assert_eq!(status, 501, "edit honesto 501");
    let (status, _) = http(
        port,
        "POST",
        "/messages/react",
        Some(r#"{"conversationId":"x","messageId":"m","emoji":"👍"}"#),
    );
    assert_eq!(status, 501, "react honesto 501");

    let (status, _) = http(port, "GET", "/media/abc", None);
    assert_eq!(status, 404, "media 404 honesto");
    let (status, _) = http(port, "GET", "/nao-existe", None);
    assert_eq!(status, 404);

    // Paginação Bridge v1.7 sobre lista vazia: página, não array nu.
    let (status, body) = http(
        port,
        "GET",
        "/conversations/qualquer/messages?limit=50",
        None,
    );
    assert_eq!(status, 200);
    assert!(body.contains("\"messages\":[]"), "página vazia: {body}");
    assert!(body.contains("\"hasMore\":false"), "página vazia: {body}");

    // Sentinela: o logout só apaga cookie.txt (+tmps dele), nada mais.
    std::fs::write(session.join("sentinel.txt"), "fica").unwrap();
    assert!(
        !std::fs::read_dir(&session)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("cookie.txt.tmp")),
        "sem tmp órfão após escrita atómica do cookie"
    );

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
}
