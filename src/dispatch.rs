// Despacho partilhado HTTP/stdio (Bridge v1.7): método -> handler.
// Mesma semântica das rotas — paridade 1:1 com common/bridge-server.mjs
// restringida ao comportamento honesto do spike (sem upstream validado:
// conversations/messages servem o cache vazio, send/edit/react = 501).
use crate::error::{BridgeError, BridgeResult};
use crate::normalize::{
    build_conversation, js_string, now_ms, parse_messenger_cookie, ConversationInput,
    CAPABILITIES,
};
use crate::state::App;
use serde_json::{json, Value};
use std::sync::Arc;

const NOT_VALIDATED: &str =
    "spike: upstream do Messenger ainda não validado — envio indisponível nesta bridge";

fn param_str(params: &Value, key: &str) -> Option<String> {
    params
        .get(key)
        .filter(|v| !v.is_null())
        .and_then(|v| js_string(Some(v)))
}

fn load_messages(app: &Arc<App>, external_id: &str) -> BridgeResult<Vec<Value>> {
    // Sem upstream validado: o cache está vazio e a resposta é [] (paridade
    // com o spike Node). Quando messenger.rs tiver o cliente real, a falta
    // em cache deve passar a chamar o fetch de thread (padrão Instagram).
    if let Some(msgs) = app
        .inner
        .lock()
        .unwrap()
        .messages_by_thread
        .get(external_id)
    {
        return Ok(msgs.clone());
    }
    Ok(Vec::new())
}

fn parse_message_limit(raw: &Value) -> BridgeResult<i64> {
    let invalid = || BridgeError::bad_request("limit inválido");
    let n: i64 = match raw {
        Value::Number(num) => {
            let f = num.as_f64().ok_or_else(invalid)?;
            if !f.is_finite() || f.fract() != 0.0 {
                return Err(invalid());
            }
            f as i64
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || !t.chars().all(|c| c.is_ascii_digit()) {
                return Err(invalid());
            }
            // Node: Number("999...9") = Infinity -> Math.min(Infinity, 200).
            // Overflow de i64 em string só de dígitos = "muito grande" = 200.
            t.parse::<i64>().unwrap_or(i64::MAX)
        }
        _ => return Err(invalid()),
    };
    if n <= 0 {
        return Err(invalid());
    }
    Ok(n.min(200))
}

/// list é Message[] ascendente. Sem limit nem before devolve a lista intacta
/// (comportamento legado, array nu). Caso contrário devolve uma página.
fn paginate_messages(list: Vec<Value>, params: &Value) -> BridgeResult<Value> {
    let has_limit = params.get("limit").map(|v| !v.is_null()).unwrap_or(false);
    let has_before = params.get("before").map(|v| !v.is_null()).unwrap_or(false);
    if !has_limit && !has_before {
        return Ok(Value::Array(list));
    }
    let limit = match params.get("limit").filter(|v| !v.is_null()) {
        Some(raw) => parse_message_limit(raw)?,
        None => 50,
    };
    let mut end = list.len();
    if let Some(before) = params.get("before").and_then(|v| v.as_str()) {
        if !before.is_empty() {
            match list
                .iter()
                .position(|m| m.get("id").and_then(|i| i.as_str()) == Some(before))
            {
                Some(idx) => end = idx,
                None => return Err(BridgeError::new("cursor inválido", 410)),
            }
        }
    }
    let start = (end as i64 - limit).max(0) as usize;
    let messages: Vec<Value> = list[start..end].to_vec();
    let has_more = start > 0;
    let mut out = serde_json::Map::new();
    out.insert("messages".into(), Value::Array(messages.clone()));
    out.insert("hasMore".into(), json!(has_more));
    if has_more {
        if let Some(first) = messages.first() {
            if let Some(id) = first.get("id").cloned() {
                out.insert("nextCursor".into(), id);
            }
        }
    }
    out.insert("total".into(), json!(list.len()));
    Ok(Value::Object(out))
}

fn conversations(app: &Arc<App>) -> BridgeResult<Value> {
    // Sem upstream validado o cache está vazio -> [] (paridade spike Node,
    // quer com quer sem cookie importado).
    let now = now_ms();
    let mut list: Vec<Value> = Vec::new();
    {
        let g = app.inner.lock().unwrap();
        for (external_id, t) in g.threads.iter() {
            list.push(build_conversation(
                &ConversationInput {
                    external_id: external_id.clone(),
                    title: t.title.clone(),
                    unread: t.unread,
                    ts: t.ts,
                    preview: t.preview.clone(),
                },
                now,
            ));
        }
    }
    list.sort_by(|a, b| {
        b.get("sortKey")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .cmp(&a.get("sortKey").and_then(|v| v.as_i64()).unwrap_or(0))
    });
    Ok(Value::Array(list))
}

fn write_cookie_file(app: &App, value: &str) -> BridgeResult<()> {
    let dir = &app.config.session_dir;
    std::fs::create_dir_all(dir)?;
    // Escrita atómica: tmp ÚNICO no mesmo dir + rename (desvio deliberado
    // e mais seguro face ao writeFileSync direto do Node). Nome único por
    // pid+instante: authCookie concorrente (stdio thread-per-line) não se
    // cruza; em erro de rename o tmp é limpo já aqui.
    let tmp = dir.join(format!(
        "cookie.txt.tmp.{}.{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::write(&tmp, value)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(e) = std::fs::rename(&tmp, app.config.cookie_file()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

fn auth_cookie(app: &Arc<App>, params: &Value) -> BridgeResult<Value> {
    let value = param_str(params, "value").unwrap_or_default();
    let value = value.trim().to_string();
    let parsed = parse_messenger_cookie(&value);
    if !parsed.ok {
        return Err(BridgeError::bad_request(format!(
            "cookie incompleto: faltam {} — copia os cookies c_user e xs de messenger.com (DevTools → Application → Cookies)",
            parsed.missing.join(", ")
        )));
    }
    // Validação leve ANTES de persistir (paridade spike Node): se a base
    // não responder, nada fica gravado nem logged_in.
    app.validate_cookie(&value)?;
    write_cookie_file(app, &value)?;
    {
        let mut g = app.inner.lock().unwrap();
        g.cookie = value;
        g.auth_state = "logged_in".to_string();
        g.auth_detail = "cookie importado — upstream por validar (spike)".to_string();
    }
    Ok(app.auth_status())
}

fn auth_logout(app: &App) -> BridgeResult<Value> {
    {
        let mut g = app.inner.lock().unwrap();
        g.cookie = String::new();
        g.auth_state = "logged_out".to_string();
        g.auth_detail = "sessão terminada nesta bridge".to_string();
        g.threads.clear();
        g.messages_by_thread.clear();
        g.first_sync_done = false;
        g.syncing = false;
    }
    // Desvio deliberado face ao rmSync recursivo da pasta de sessão do
    // Node: apaga só cookie.txt (+ tmps de escrita atómica órfãos dessa
    // escrita interrompida; documentado no README).
    let _ = std::fs::remove_file(app.config.cookie_file());
    if let Ok(entries) = std::fs::read_dir(&app.config.session_dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("cookie.txt.tmp")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(json!({ "ok": true }))
}

pub fn dispatch(app: &Arc<App>, method: &str, params: &Value) -> BridgeResult<Value> {
    let params = if params.is_null() {
        &Value::Object(Default::default())
    } else {
        params
    };
    match method {
        "health" => Ok(json!({ "ok": true })),
        "capabilities" => Ok(json!({
            "capabilities": CAPABILITIES,
            "protocol": "bridge/1.7",
            "features": ["messages.page"],
        })),
        "conversations" => conversations(app),
        "messages" => {
            let conversation_id = param_str(params, "conversationId").unwrap_or_default();
            let list = load_messages(app, &conversation_id)?;
            paginate_messages(list, params)
        }
        "send" | "edit" | "react" => Err(BridgeError::not_implemented(NOT_VALIDATED)),
        "typing" => Err(BridgeError::not_implemented(
            "typing não implementado nesta bridge",
        )),
        "read" => Err(BridgeError::not_implemented(
            "read não implementado nesta bridge",
        )),
        "delete" => Err(BridgeError::not_implemented(
            "delete não implementado nesta bridge",
        )),
        "search" => Err(BridgeError::not_implemented(
            "search não implementado nesta bridge",
        )),
        "hide" => Err(BridgeError::not_found("hide não implementado nesta bridge")),
        "getMedia" => Err(BridgeError::not_found("media não suportado nesta bridge")),
        "getMediaFile" => Err(BridgeError::not_found("media não encontrada")),
        "authStatus" => Ok(app.auth_status()),
        "authQr" => Err(BridgeError::bad_request(
            "o Messenger liga-se por cookie, não por QR",
        )),
        "authCookie" => auth_cookie(app, params),
        "authLogout" => auth_logout(app),
        "setupInstall" | "setupCancel" => Err(BridgeError::not_implemented(
            "setup não suportado nesta bridge",
        )),
        _ => Err(BridgeError::not_found(format!(
            "método desconhecido: {method}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs(n: usize) -> Vec<Value> {
        (0..n).map(|i| json!({ "id": format!("t:m{i}") })).collect()
    }

    fn test_app() -> Arc<App> {
        let cfg = crate::config::Config {
            port: 0,
            api_base: "http://127.0.0.1:1".into(),
            session_dir: std::env::temp_dir(),
            poll_ms: 0,
            stdio: false,
            bridge_token: None,
        };
        App::new(cfg)
    }

    #[test]
    fn paginacao_legada_e_pagina() {
        let all = paginate_messages(msgs(3), &json!({})).unwrap();
        assert!(all.is_array());
        let page = paginate_messages(msgs(120), &json!({ "limit": 50 })).unwrap();
        assert_eq!(page["messages"].as_array().unwrap().len(), 50);
        assert_eq!(page["messages"][0]["id"], "t:m70");
        assert_eq!(page["hasMore"], true);
        assert_eq!(page["nextCursor"], "t:m70");
        assert_eq!(page["total"], 120);
    }

    #[test]
    fn paginacao_cursor_e_erros() {
        let page = paginate_messages(msgs(10), &json!({ "before": "t:m3" })).unwrap();
        assert_eq!(page["messages"].as_array().unwrap().len(), 3);
        assert_eq!(page["hasMore"], false);
        assert_eq!(
            paginate_messages(msgs(3), &json!({ "before": "t:zzz" }))
                .unwrap_err()
                .status,
            410
        );
        assert_eq!(
            paginate_messages(msgs(3), &json!({ "limit": 0 }))
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            paginate_messages(msgs(3), &json!({ "limit": "abc" }))
                .unwrap_err()
                .status,
            400
        );
        let page = paginate_messages(msgs(250), &json!({ "limit": 9999 })).unwrap();
        assert_eq!(page["messages"].as_array().unwrap().len(), 200);
        // Node: Number("999...") = Infinity -> cortado a 200, não 400.
        let page = paginate_messages(
            msgs(250),
            &json!({ "limit": "99999999999999999999999" }),
        )
        .unwrap();
        assert_eq!(page["messages"].as_array().unwrap().len(), 200);
    }

    #[test]
    fn spike_honesto_501_e_404() {
        let app = test_app();
        for method in ["send", "edit", "react"] {
            let err = dispatch(&app, method, &json!({ "conversationId": "x", "text": "olá" }))
                .unwrap_err();
            assert_eq!(err.status, 501, "{method}");
            assert_eq!(err.message, NOT_VALIDATED, "{method}");
        }
        assert_eq!(dispatch(&app, "typing", &json!({})).unwrap_err().status, 501);
        assert_eq!(dispatch(&app, "read", &json!({})).unwrap_err().status, 501);
        assert_eq!(dispatch(&app, "delete", &json!({})).unwrap_err().status, 501);
        assert_eq!(dispatch(&app, "search", &json!({})).unwrap_err().status, 501);
        assert_eq!(dispatch(&app, "hide", &json!({})).unwrap_err().status, 404);
        assert_eq!(dispatch(&app, "getMedia", &json!({})).unwrap_err().status, 404);
        assert_eq!(dispatch(&app, "getMediaFile", &json!({})).unwrap_err().status, 404);
        assert_eq!(dispatch(&app, "setupInstall", &json!({})).unwrap_err().status, 501);
        assert_eq!(dispatch(&app, "setupCancel", &json!({})).unwrap_err().status, 501);
        assert_eq!(dispatch(&app, "authQr", &json!({})).unwrap_err().status, 400);
        assert_eq!(dispatch(&app, "metodoX", &json!({})).unwrap_err().status, 404);
        assert_eq!(dispatch(&app, "health", &json!({})).unwrap(), json!({ "ok": true }));
    }

    #[test]
    fn capabilities_vazias_e_listas_vazias() {
        let app = test_app();
        let caps = dispatch(&app, "capabilities", &json!({})).unwrap();
        assert_eq!(caps["capabilities"], json!([]));
        assert_eq!(caps["protocol"], "bridge/1.7");
        assert_eq!(caps["features"], json!(["messages.page"]));
        // sem cookie também: paridade com o spike Node ([] e não 409)
        assert_eq!(dispatch(&app, "conversations", &json!({})).unwrap(), json!([]));
        assert_eq!(
            dispatch(&app, "messages", &json!({ "conversationId": "qualquer" })).unwrap(),
            json!([])
        );
        let page = dispatch(
            &app,
            "messages",
            &json!({ "conversationId": "qualquer", "limit": 50 }),
        )
        .unwrap();
        assert_eq!(page["messages"], json!([]));
        assert_eq!(page["hasMore"], false);
        assert_eq!(page["total"], 0);
    }

    #[test]
    fn cookie_valido_base_morta_502_sem_persistir() {
        let app = test_app(); // api_base 127.0.0.1:1 — nada escuta
        let err = dispatch(
            &app,
            "authCookie",
            &json!({ "value": "c_user=123; xs=fake" }),
        )
        .unwrap_err();
        assert_eq!(err.status, 502);
        let g = app.inner.lock().unwrap();
        assert_eq!(g.cookie, "", "validação falhou: cookie não fica em memória");
        assert_ne!(g.auth_state, "logged_in");
    }

    #[test]
    fn cookie_incompleto_400_sem_persistir() {
        let app = test_app();
        let err = dispatch(&app, "authCookie", &json!({ "value": "sessionid=só-isto" }))
            .unwrap_err();
        assert_eq!(err.status, 400);
        assert!(err.message.contains("faltam c_user, xs"), "{}", err.message);
        assert_eq!(app.inner.lock().unwrap().cookie, "");
    }
}
