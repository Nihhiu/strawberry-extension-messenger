// Transporte HTTP mínimo sobre std::net (Fase 0: sem tiny_http/axum —
// o cliente faz pedidos curtos e tolera `Connection: close`; SSE fica
// aberto com heartbeat de 15 s como no harness Node).
// Rotas e semântica espelham common/bridge-server.mjs §rotas.
use crate::dispatch::dispatch;
use crate::error::BridgeError;
use crate::state::App;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

const CORS: [(&str, &str); 3] = [
    ("Access-Control-Allow-Origin", "*"),
    (
        "Access-Control-Allow-Headers",
        "Content-Type, Authorization, X-Bridge-Token",
    ),
    ("Access-Control-Allow-Methods", "GET, POST, OPTIONS"),
];

fn percent_decode(s: &str, plus_as_space: bool) -> String {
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
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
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

struct Request {
    method: String,
    path: String, // só pathname (sem query), percent-encoded como veio
    query: HashMap<String, String>,
    headers: HashMap<String, String>, // chaves em minúsculas
    body: Vec<u8>,
}

/// Tetos de leitura pré-auth: sem isto, um Content-Length/chunk gigante
/// declarado pelo cliente alocava antes de qualquer verificação de token
/// (e com panic="abort" no release, um OOM aborta o sidecar inteiro).
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

fn valid_percent_encoding(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len()
                || !matches!(b[i + 1], b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F')
                || !matches!(b[i + 2], b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F')
            {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

fn read_request(reader: &mut BufReader<TcpStream>) -> std::io::Result<Option<Request>> {
    let mut first = String::new();
    match reader.read_line(&mut first) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    let mut header_bytes = first.len();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        header_bytes += line.len();
        if header_bytes > MAX_HEADER_BYTES {
            return Ok(None);
        }
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(idx) = line.find(':') {
            let key = line[..idx].trim().to_ascii_lowercase();
            let value = line[idx + 1..].trim().to_string();
            headers.insert(key, value);
        }
    }
    let mut body: Vec<u8> = Vec::new();
    if headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
    {
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line)?;
            let size_str = size_line.trim().split(';').next().unwrap_or("0");
            let size = usize::from_str_radix(size_str, 16).unwrap_or(0);
            if size > MAX_BODY_BYTES || body.len() + size > MAX_BODY_BYTES {
                return Ok(None);
            }
            if size == 0 {
                // trailers até linha vazia
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk)?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        if len > MAX_BODY_BYTES {
            return Ok(None);
        }
        if len > 0 {
            body = vec![0u8; len];
            reader.read_exact(&mut body)?;
        }
    }
    let (path, query_raw) = match target.find('?') {
        Some(idx) => (target[..idx].to_string(), target[idx + 1..].to_string()),
        None => (target.clone(), String::new()),
    };
    let mut query: HashMap<String, String> = HashMap::new();
    for pair in query_raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut it = pair.splitn(2, '=');
        let k = percent_decode(it.next().unwrap_or(""), true);
        let v = percent_decode(it.next().unwrap_or(""), true);
        // Node URLSearchParams.get devolve o PRIMEIRO valor duplicado.
        query.entry(k).or_insert(v);
    }
    Ok(Some(Request {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra: &[(&str, String)],
) {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "OK",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n");
    for (k, v) in CORS {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn send_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let raw = body.to_string();
    write_response(stream, status, "application/json", raw.as_bytes(), &[]);
}

fn send_error(stream: &mut TcpStream, status: u16, message: &str) {
    send_json(stream, status, &json!({ "error": message }));
}

fn authorized(app: &App, req: &Request) -> bool {
    let Some(token) = &app.config.bridge_token else {
        return true;
    };
    if let Some(auth) = req.headers.get("authorization") {
        let mut parts = auth.splitn(2, |c: char| c.is_whitespace());
        let scheme = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("").trim();
        if scheme.eq_ignore_ascii_case("Bearer") && value == token {
            return true;
        }
    }
    if req
        .headers
        .get("x-bridge-token")
        .map(|v| v == token)
        .unwrap_or(false)
    {
        return true;
    }
    req.path == "/events" && req.query.get("token").map(|v| v == token).unwrap_or(false)
}

fn read_json_body(req: &Request) -> Result<Value, BridgeError> {
    if req.body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&req.body)
        .map_err(|e| BridgeError::new(format!("JSON inválido: {e}"), 500))
}

fn handle(app: &Arc<App>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(_) => return,
    };
    let req = match read_request(&mut reader) {
        Ok(Some(r)) => r,
        _ => return,
    };
    let path = req.path.clone();

    let respond_dispatch = |stream: &mut TcpStream, method: &str, params: Value| match dispatch(
        app, method, &params,
    ) {
        Ok(result) => send_json(stream, 200, &result),
        Err(e) => {
            eprintln!(
                "[bridge:{}] {} {} falhou: {}",
                app.config.port, req.method, path, e.message
            );
            send_error(stream, e.status, &e.message);
        }
    };

    if req.method == "OPTIONS" {
        write_response(&mut stream, 204, "text/plain", &[], &[]);
        return;
    }
    if req.method == "GET" && path == "/health" {
        send_json(&mut stream, 200, &json!({ "ok": true }));
        return;
    }
    if !authorized(app, &req) {
        send_error(
            &mut stream,
            401,
            "não autorizado: token da bridge em falta ou inválido",
        );
        return;
    }

    // Rotas com corpo JSON (POST /messages/*, /auth/cookie...)
    let body_json = |stream: &mut TcpStream| -> Option<Value> {
        match read_json_body(&req) {
            Ok(v) => Some(v),
            Err(e) => {
                send_error(stream, e.status, &e.message);
                None
            }
        }
    };

    if req.method == "GET" && path == "/capabilities" {
        respond_dispatch(&mut stream, "capabilities", json!({}));
        return;
    }
    if req.method == "GET" && path == "/conversations" {
        respond_dispatch(&mut stream, "conversations", json!({}));
        return;
    }

    // /conversations/:id/messages[/search]
    let segments: Vec<&str> = path.split('/').collect();
    // ["", "conversations", ":id", "messages", ...]
    // :id vazio não casa a rota no Node ([^/]+) -> cai no 404 final.
    if segments.len() >= 4
        && segments[1] == "conversations"
        && segments[3] == "messages"
        && !segments[2].is_empty()
    {
        // decodeURIComponent do Node lança em % malformado -> 500.
        if !valid_percent_encoding(segments[2]) {
            send_error(&mut stream, 500, "URI malformed");
            return;
        }
        let conversation_id = percent_decode(segments[2], false);
        if req.method == "GET" && segments.len() == 4 {
            let mut params = json!({ "conversationId": conversation_id });
            if let Some(l) = req.query.get("limit") {
                params["limit"] = json!(l);
            }
            if let Some(b) = req.query.get("before") {
                params["before"] = json!(b);
            }
            respond_dispatch(&mut stream, "messages", params);
            return;
        }
        if req.method == "GET" && segments.len() == 5 && segments[4] == "search" {
            send_error(&mut stream, 501, "search não implementado nesta bridge");
            return;
        }
    }

    if req.method == "GET" && path == "/events" {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let _ = stream.write_all(b": strawberry-bridge\n\n");
        let _ = stream.flush();
        let Ok(mut clone) = stream.try_clone() else {
            return;
        };
        let registered = match clone.try_clone() {
            Ok(s) => s,
            Err(_) => match stream.try_clone() {
                Ok(s) => s,
                Err(_) => return,
            },
        };
        let dead_peer = registered.peer_addr().ok();
        app.register_sse(registered);
        // Heartbeat 15 s; escrita falhada = cliente caído: remove a entrada
        // desta ligação da lista (por peer) para não fugar fds/entradas.
        let clients = Arc::clone(&app.sse_clients);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(15));
            if clone.write_all(b": ping\n\n").is_err() || clone.flush().is_err() {
                if let Some(p) = dead_peer {
                    clients
                        .lock()
                        .unwrap()
                        .retain(|s| s.peer_addr().ok() != Some(p));
                }
                break;
            }
        });
        // A ligação fica aberta: esta thread de pedido termina, mas o
        // socket vive nos clones da lista SSE + heartbeat (drop dos
        // outros handles não fecha — são fds duplicados do mesmo socket).
        return;
    }

    if req.method == "GET" && segments.len() == 3 && segments[1] == "media" {
        send_error(
            &mut stream,
            404,
            &format!("not found: {} {}", req.method, path),
        );
        return;
    }

    let post_dispatch: [(&str, &str); 7] = [
        ("/messages/send", "send"),
        ("/messages/edit", "edit"),
        ("/messages/react", "react"),
        ("/messages/typing", "typing"),
        ("/messages/read", "read"),
        ("/messages/delete", "delete"),
        ("/messages/hide", "hide"),
    ];
    if req.method == "POST" {
        for (route, method) in post_dispatch {
            if path == route {
                if let Some(params) = body_json(&mut stream) {
                    respond_dispatch(&mut stream, method, params);
                }
                return;
            }
        }
    }

    if path.starts_with("/auth/") {
        match (req.method.as_str(), path.as_str()) {
            ("GET", "/auth/status") => respond_dispatch(&mut stream, "authStatus", json!({})),
            ("GET", "/auth/qr") => respond_dispatch(&mut stream, "authQr", json!({})),
            ("POST", "/auth/cookie") => {
                if let Some(params) = body_json(&mut stream) {
                    respond_dispatch(&mut stream, "authCookie", params);
                }
            }
            ("POST", "/auth/logout") => {
                if let Some(params) = body_json(&mut stream) {
                    respond_dispatch(&mut stream, "authLogout", params);
                }
            }
            _ => send_error(
                &mut stream,
                404,
                &format!("not found: {} {}", req.method, path),
            ),
        }
        return;
    }

    if req.method == "POST" && path == "/setup/install" {
        if let Some(params) = body_json(&mut stream) {
            respond_dispatch(&mut stream, "setupInstall", params);
        }
        return;
    }
    if req.method == "POST" && path == "/setup/cancel" {
        if let Some(params) = body_json(&mut stream) {
            respond_dispatch(&mut stream, "setupCancel", params);
        }
        return;
    }

    send_error(
        &mut stream,
        404,
        &format!("not found: {} {}", req.method, path),
    );
}

pub fn run(app: Arc<App>) {
    let listener =
        TcpListener::bind(("127.0.0.1", app.config.port)).expect("bind à porta da bridge HTTP");
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let app = Arc::clone(&app);
                std::thread::spawn(move || handle(&app, s));
            }
            Err(_) => continue,
        }
    }
}
