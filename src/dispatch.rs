// Despacho partilhado HTTP/stdio (Bridge v1.7): método -> handler.
// Conversations/messages/send/read falam com o upstream LS real via
// messenger.rs; edit/react continuam 501 honesto (sem task validada).
use crate::error::{BridgeError, BridgeResult};
use crate::messenger::{
    compute_members, is_group_thread, probe_session_with_cookie, refresh_cached_authors,
};
use crate::normalize::{
    build_conversation, build_message, js_string, now_ms, parse_messenger_cookie,
    ConversationInput, MessageInput, PROVIDER_ID, CAPABILITIES,
};
use crate::state::App;
use serde_json::{json, Value};
use std::sync::Arc;

const NOT_VALIDATED: &str =
    "operação não suportada nesta bridge — edição e reações não têm task validada no Messenger web";

fn param_str(params: &Value, key: &str) -> Option<String> {
    params
        .get(key)
        .filter(|v| !v.is_null())
        .and_then(|v| js_string(Some(v)))
}

fn external_of(conversation_id: &str) -> String {
    match conversation_id.find(':') {
        Some(idx) => conversation_id[idx + 1..].to_string(),
        None => conversation_id.to_string(),
    }
}

/// Mensagens para servir: `fetch_thread_messages` devolve a cache
/// quando ela já termina na última atividade conhecida da thread e
/// pede a janela mais recente (task 228) quando está vazia ou ficou
/// para trás do snapshot — nunca serve a cache antiga só por existir.
/// Autores são re-resolvidos dinamicamente contra os contactos
/// atuais dentro desse fetch.
fn load_messages(app: &Arc<App>, external_id: &str) -> BridgeResult<Vec<Value>> {
    app.fetch_thread_messages(external_id)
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
    if app.inner.lock().unwrap().cookie.is_empty() {
        return Ok(json!([]));
    }
    app.sync_now()?;
    {
        // Autores/previews resolvidos contra contactos atuais.
        let mut g = app.inner.lock().unwrap();
        refresh_cached_authors(&mut g);
    }
    let now = now_ms();
    let mut list: Vec<Value> = Vec::new();
    {
        let g = app.inner.lock().unwrap();
        let keys: Vec<String> = g.threads.keys().cloned().collect();
        for external_id in keys {
            let t = &g.threads[&external_id];
            let group = is_group_thread(&g, &external_id, t);
            let members = if group {
                compute_members(&g, &external_id)
            } else {
                Vec::new()
            };
            // Título: guardado; senão o único outro participante; senão fallback.
            let dm_other_id: Option<String> = if !group {
                g.thread_participants
                    .get(&external_id)
                    .and_then(|parts| {
                        let others: Vec<&String> = parts
                            .keys()
                            .filter(|id| id.as_str() != g.self_id.as_str())
                            .collect();
                        if others.len() == 1 {
                            Some(others[0].clone())
                        } else {
                            None
                        }
                    })
            } else {
                None
            };
            let title = if !t.title.is_empty() {
                t.title.clone()
            } else if members
                .iter()
                .filter(|m| m.get("isSelf") != Some(&Value::Bool(true)))
                .count()
                == 1
            {
                let first_other = members
                    .iter()
                    .find(|m| m.get("isSelf") != Some(&Value::Bool(true)))
                    .expect("count==1");
                first_other
                    .get("name")
                    .and_then(|n| n.as_str())
                    .filter(|n| !n.is_empty())
                    .unwrap_or("Desconhecido")
                    .to_string()
            } else if let Some(parts) = g.thread_participants.get(&external_id) {
                let others: Vec<&String> = parts
                    .keys()
                    .filter(|id| id.as_str() != g.self_id.as_str())
                    .collect();
                if others.len() == 1 {
                    let id = others[0];
                    let entry_name = parts
                        .get(id)
                        .map(|e| e.nickname.clone())
                        .unwrap_or_default();
                    if !entry_name.is_empty() {
                        entry_name
                    } else {
                        g.contacts
                            .get(id)
                            .map(|c| c.name.clone())
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| "Desconhecido".to_string())
                    }
                } else if group {
                    "Grupo".to_string()
                } else {
                    "Desconhecido".to_string()
                }
            } else if group {
                "Grupo".to_string()
            } else if !t.snippet_sender.is_empty() {
                g.contacts
                    .get(&t.snippet_sender)
                    .map(|c| c.name.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "Desconhecido".to_string())
            } else {
                "Desconhecido".to_string()
            };
            let cached = g.messages_by_thread.get(&external_id);
            let preview = if !t.preview.is_empty() {
                t.preview.clone()
            } else {
                cached
                    .and_then(|m| m.last())
                    .and_then(|m| m.get("text").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string()
            };
            // Avatar da conversa: foto da thread; em DM sem foto, a
            // foto do único outro participante (contacto).
            let avatar_url = t
                .avatar_url
                .clone()
                .filter(|u| !u.is_empty())
                .or_else(|| {
                    dm_other_id.as_ref().and_then(|id| {
                        g.contacts
                            .get(id)
                            .map(|c| c.avatar_url.clone())
                            .filter(|u| !u.is_empty())
                    })
                });
            let last_outbound_ts = cached.and_then(|msgs| {
                msgs.iter()
                    .filter(|m| m.get("side").and_then(|s| s.as_str()) == Some("out"))
                    .filter_map(|m| m.get("ts").and_then(|v| crate::ls::num_i64(v)))
                    .max()
            });
            list.push(build_conversation(
                &ConversationInput {
                    external_id: external_id.clone(),
                    title,
                    unread: t.unread,
                    ts: t.ts,
                    preview,
                    kind: if group { "group".into() } else { "dm".into() },
                    members,
                    last_outbound_ts,
                    avatar_url,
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
    // Cola com aspas à volta (copiar de DevTools) não pode partir a sessão.
    let value = value.trim().trim_matches('"').trim().to_string();
    let parsed = parse_messenger_cookie(&value);
    if !parsed.ok {
        return Err(BridgeError::bad_request(format!(
            "cookie incompleto: faltam {} — copia os cookies c_user e xs de messenger.com (DevTools → Application → Cookies)",
            parsed.missing.join(", ")
        )));
    }
    // Probe/bootstrap com o candidato ANTES de persistir: base morta ->
    // 502 "não foi possível contactar..." e nada fica gravado nem logged_in.
    let bootstrapped = probe_session_with_cookie(&value, &app.client, &app.config.api_base)?;
    write_cookie_file(app, &value)?;
    app.adopt_bootstrap(value, bootstrapped);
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
    app.reset_session_state();
    // Desvio deliberado face ao rmSync recursivo da pasta de sessão do
    // Node: apaga só cookie.txt (+ tmps de escrita atómica órfãos dessa
    // escrita interrompida; documentado no README). Outros ficheiros
    // da pasta de sessão sobrevivem.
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

fn reply_source_of(params: &Value, external_id: &str) -> Option<String> {
    let rt = params.get("replyTo").filter(|v| !v.is_null())?;
    let raw = match rt {
        Value::Object(_) => rt
            .get("id")
            .and_then(|v| js_string(Some(v)))
            .unwrap_or_default(),
        _ => js_string(Some(rt)).unwrap_or_default(),
    };
    if raw.is_empty() {
        return None;
    }
    let full_prefix = format!("{PROVIDER_ID}:{external_id}:");
    if let Some(rest) = raw.strip_prefix(&full_prefix) {
        return Some(rest.to_string());
    }
    let ext_prefix = format!("{external_id}:");
    if let Some(rest) = raw.strip_prefix(&ext_prefix) {
        return Some(rest.to_string());
    }
    Some(raw)
}

fn send(app: &Arc<App>, params: &Value) -> BridgeResult<Value> {
    if params
        .get("attachments")
        .and_then(|a| a.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false)
    {
        return Err(BridgeError::not_implemented(
            "envio de mídia ainda não suportado nesta bridge",
        ));
    }
    let external_id = external_of(&param_str(params, "conversationId").unwrap_or_default());
    let text = param_str(params, "text").unwrap_or_default();
    if text.trim().is_empty() {
        return Err(BridgeError::bad_request("mensagem vazia"));
    }
    if app.inner.lock().unwrap().cookie.is_empty() {
        return Err(BridgeError::session_expired(502));
    }
    let reply_source = reply_source_of(params, &external_id);
    let id = app.send_text(&external_id, &text, reply_source)?;

    // Push otimista só se a resposta do upstream ainda não inseriu esta
    // mensagem na cache (send_text pode já tê-la aplicado).
    let ts = now_ms();
    let already = {
        let g = app.inner.lock().unwrap();
        g.messages_by_thread
            .get(&external_id)
            .map(|list| {
                list.iter()
                    .any(|m| m.get("id").and_then(|i| i.as_str()) == Some(id.as_str()))
            })
            .unwrap_or(false)
    };
    if !already {
        let (self_name, self_id_for_msg) = {
            let g = app.inner.lock().unwrap();
            let n = g
                .contacts
                .get(&g.self_id)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            let name = if n.is_empty() {
                "Eu".to_string()
            } else {
                n
            };
            (name, g.self_id.clone())
        };
        let reply_to = params.get("replyTo").filter(|v| !v.is_null()).cloned();
        let message = build_message(&MessageInput {
            id: id.clone(),
            conversation_id: format!("{PROVIDER_ID}:{external_id}"),
            side: "out".to_string(),
            author_name: self_name,
            author_id: self_id_for_msg,
            text: text.clone(),
            ts,
            status: "delivered".to_string(),
            reply_to,
            attachments: None,
        });
        let mut g = app.inner.lock().unwrap();
        let list = g.messages_by_thread.entry(external_id.clone()).or_default();
        list.push(message);
        let excess = list.len().saturating_sub(100);
        if excess > 0 {
            list.drain(..excess);
        }
        let self_id = g.self_id.clone();
        if let Some(info) = g.threads.get_mut(&external_id) {
            info.ts = ts;
            info.preview = text.clone();
            if !self_id.is_empty() {
                info.snippet_sender = self_id;
            }
        }
    }
    Ok(json!({ "id": id, "status": "delivered" }))
}

fn read(app: &Arc<App>, params: &Value) -> BridgeResult<Value> {
    if app.inner.lock().unwrap().cookie.is_empty() {
        return Err(BridgeError::session_expired(502));
    }
    let external_id = external_of(&param_str(params, "conversationId").unwrap_or_default());
    // Watermark: max ts das messageIds pedidas na cache; senão o max ts
    // da thread em cache; senão o ts guardado da thread.
    let mut requested: Vec<String> = Vec::new();
    if let Some(arr) = params.get("messageIds").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = js_string(Some(v)) {
                requested.push(s);
            }
        }
    }
    if let Some(one) = param_str(params, "messageId") {
        requested.push(one);
    }
    let watermark = {
        let g = app.inner.lock().unwrap();
        let msgs = g.messages_by_thread.get(&external_id);
        let mut wm: Option<i64> = None;
        if let Some(list) = msgs {
            for m in list {
                let mid = m.get("id").and_then(|i| i.as_str()).unwrap_or("");
                let hit = requested.iter().any(|r| {
                    mid == r
                        || mid.ends_with(&format!(":{r}"))
                        || r.ends_with(&format!(":{mid}"))
                });
                if hit {
                    let ts = m.get("ts").and_then(crate::ls::num_i64).unwrap_or(0);
                    wm = Some(wm.map(|w: i64| w.max(ts)).unwrap_or(ts));
                }
            }
            if wm.is_none() {
                wm = list
                    .iter()
                    .filter_map(|m| m.get("ts").and_then(crate::ls::num_i64))
                    .max();
            }
        }
        wm.unwrap_or_else(|| {
            g.threads
                .get(&external_id)
                .map(|t| t.ts)
                .unwrap_or(0)
        })
    };
    app.mark_read(&external_id, watermark)?;
    app.broadcast(json!({
        "type": "conversation.updated",
        "conversationId": format!("{PROVIDER_ID}:{external_id}"),
    }));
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
            let external_id = external_of(&conversation_id);
            let mut list = load_messages(app, &external_id)?;
            // Paginação para trás a partir da mensagem mais antiga da
            // janela em cache: tenta buscar histórico mais antigo
            // (task 228 ancorada nessa mensagem). Falha de rede/sync
            // degrada para a cache já carregada — a página continua
            // a ser servida a partir do que existe.
            if let Some(before) = params.get("before").and_then(|v| v.as_str()) {
                if !before.is_empty() {
                    let at_oldest = list
                        .first()
                        .and_then(|m| m.get("id").and_then(|i| i.as_str()))
                        == Some(before);
                    if at_oldest {
                        if let Ok(older) = app.fetch_older_thread_messages(&external_id) {
                            if !older.is_empty() {
                                list = older;
                            }
                        }
                    }
                }
            }
            paginate_messages(list, params)
        }
        "send" => send(app, params),
        "edit" | "react" => Err(BridgeError::not_implemented(NOT_VALIDATED)),
        "typing" => Err(BridgeError::not_implemented(
            "typing não implementado nesta bridge",
        )),
        "read" => read(app, params),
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
            doctor: false,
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
    fn honesto_501_e_404_e_sessao() {
        let app = test_app();
        for method in ["edit", "react"] {
            let err = dispatch(&app, method, &json!({ "conversationId": "x", "text": "olá" }))
                .unwrap_err();
            assert_eq!(err.status, 501, "{method}");
            assert_eq!(err.message, NOT_VALIDATED, "{method}");
        }
        assert_eq!(dispatch(&app, "typing", &json!({})).unwrap_err().status, 501);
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
        // send/read sem cookie -> sessão expirada (502 com marcador), não 501.
        let err = dispatch(&app, "send", &json!({ "conversationId": "x", "text": "olá" }))
            .unwrap_err();
        assert_eq!(err.status, 502);
        assert!(err.message.contains("SESSION_EXPIRED"), "{}", err.message);
        let err = dispatch(&app, "read", &json!({ "conversationId": "x" })).unwrap_err();
        assert_eq!(err.status, 502);
        assert!(err.message.contains("SESSION_EXPIRED"), "{}", err.message);
        // texto vazio -> 400 mesmo antes da sessão.
        assert_eq!(
            dispatch(&app, "send", &json!({ "conversationId": "x", "text": " " }))
                .unwrap_err()
                .status,
            400
        );
    }

    #[test]
    fn capabilities_novas_e_listas_sem_cookie() {
        let app = test_app();
        let caps = dispatch(&app, "capabilities", &json!({})).unwrap();
        assert_eq!(caps["capabilities"], json!(["sendText", "readReceipts"]));
        assert_eq!(caps["protocol"], "bridge/1.7");
        assert_eq!(caps["features"], json!(["messages.page"]));
        // sem cookie: [] honesto, sem rede.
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
    fn messages_re_resolve_autor_dinamicamente() {
        // Mensagem em cache com o nome antigo congelado; o contacto já
        // existe — a leitura re-resolve authorName (e authorId fica).
        let app = test_app();
        {
            let mut g = app.inner.lock().unwrap();
            g.self_id = "1000".into();
            g.contacts.insert(
                "2002".into(),
                crate::state::ContactInfo {
                    name: "Ana Martins".into(),
                    avatar_url: "https://x/ana.jpg".into(),
                },
            );
            g.messages_by_thread.insert(
                "1001".into(),
                vec![
                    json!({
                        "id": "1001:m1", "conversationId": "com.strawberry.messenger:1001",
                        "side": "in", "authorName": "Messenger", "authorId": "2002",
                        "text": "oi", "ts": 2000, "status": "received"
                    }),
                    json!({
                        "id": "1001:m2", "conversationId": "com.strawberry.messenger:1001",
                        "side": "out", "authorName": "Messenger", "authorId": "1000",
                        "text": "olá", "ts": 3000, "status": "delivered"
                    }),
                ],
            );
        }
        let msgs = dispatch(
            &app,
            "messages",
            &json!({ "conversationId": "com.strawberry.messenger:1001" }),
        )
        .unwrap();
        let arr = msgs.as_array().unwrap();
        assert_eq!(arr[0]["authorName"], "Ana Martins");
        assert_eq!(arr[0]["authorId"], "2002");
        // Out sem contacto do self -> "Eu", nunca "Messenger".
        assert_eq!(arr[1]["authorName"], "Eu");
        // Paginar antes da mais antiga sem rede (sem cookie): página
        // vazia honesta, sem erro de cursor.
        let page = dispatch(
            &app,
            "messages",
            &json!({
                "conversationId": "com.strawberry.messenger:1001",
                "limit": 50, "before": "1001:m1"
            }),
        )
        .unwrap();
        assert_eq!(page["messages"], json!([]));
        assert_eq!(page["hasMore"], false);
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
        assert!(err.message.contains("não foi possível contactar"), "{}", err.message);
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
