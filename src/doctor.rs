// Modo de diagnóstico dev-only (`MESSENGER_DOCTOR=1`, ver config.rs
// e main.rs): testa a sessão JÁ existente contra variantes
// controladas do 1.º pedido de sync db1, para separar a subcausa do
// `field_exception` (versão LS / sync_params por canal) de
// sessão/host.
//
// Regras deste módulo:
// - NÃO arranca polling nem servidor (HTTP/stdio); main sai antes.
// - Corre no máximo ~10 pedidos sequenciais (baseline incluído),
//   sem fuzzing, e PARA na primeira variante que devolver calls.
// - Imprime só: nome da variante, status HTTP, mensagem/código de
//   erro GraphQL SANITIZADOS e nº de calls. Nunca imprime cookie,
//   tokens, ids reais nem conteúdo de mensagens/valores de canais.
//   O bootstrap é reportado apenas em booleanos/agregados (presenças
//   e NOMES dos canais de sync_params, contagem de cookies).
use crate::messenger::{sanitize_error_text, LsPostOptions, SyncParamsChannels};
use crate::state::App;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// Uma variante controlada do pedido de sync baseline.
pub(crate) struct DoctorVariant {
    pub name: &'static str,
    pub payload: Value,
    pub options: LsPostOptions,
}

/// Payload baseline = forma atual do 1.º sync db1 em `sync_inner`
/// (sem cursor): database 1, epoch_id 0 (número),
/// last_applied_cursor null, version = VersionID extraído (ou 0 SÓ
/// como sonda de diagnóstico quando a extração falhou — o sync
/// normal recusa version:0 com LS_VERSION_NOT_FOUND), COM
/// `sync_params` = string `mailbox` quando o canal foi extraído
/// (produção desde a confirmação live do doctor: db1 com mailbox →
/// calls>0; sem `sync_params` → `field_exception`), SEM
/// failure_count (campo só da forma socket). Sem mailbox extraído,
/// o baseline omite `sync_params` como a produção.
pub(crate) fn baseline_sync_payload(
    schema_version: Option<i64>,
    channels: &SyncParamsChannels,
) -> Value {
    let mut payload = Map::new();
    payload.insert("database".into(), json!(1));
    payload.insert("epoch_id".into(), json!(0));
    payload.insert("last_applied_cursor".into(), Value::Null);
    payload.insert("version".into(), json!(schema_version.unwrap_or(0)));
    if let Some(mb) = channels.mailbox.as_deref().filter(|s| !s.is_empty()) {
        payload.insert("sync_params".into(), Value::String(mb.to_string()));
    }
    Value::Object(payload)
}

fn with_payload_mutation<F>(base: &Value, f: F) -> Value
where
    F: FnOnce(&mut Map<String, Value>),
{
    let mut payload = base.clone();
    if let Value::Object(map) = &mut payload {
        f(map);
    }
    payload
}

fn same_variant(a: &DoctorVariant, payload: &Value, options: &LsPostOptions) -> bool {
    a.payload == *payload
        && a.options.payload_as_object == options.payload_as_object
        && a.options.request_type_as_string == options.request_type_as_string
        && a.options.origin_override == options.origin_override
}

/// Conjunto LIMITADO de variantes (baseline incluído, <= 10 pedidos
/// no total), alinhadas à produção atual — o baseline db1 já leva
/// `sync_params` mailbox quando disponível (confirmado live), pelo
/// que `sync_params-mailbox` força a mesma coisa que o baseline e é
/// deduplicado. Variantes úteis de UMA dimensão face ao baseline:
/// omitir `sync_params` (diagnóstico do contraste live), forçar os
/// canais contact/e2ee como string (ou o fallback locale quando não
/// há canal mailbox extraído), version 0/omitida (0 só se o VersionID
/// extraído for != 0), omissão do cursor e Origin/Referer em
/// messenger.com. Variantes com payload+opções idênticos a outra
/// anterior são deduplicadas.
pub(crate) fn build_doctor_variants(
    schema_version: Option<i64>,
    channels: &SyncParamsChannels,
) -> Vec<DoctorVariant> {
    let base = baseline_sync_payload(schema_version, channels);
    let mut variants: Vec<DoctorVariant> = vec![DoctorVariant {
        name: "baseline",
        payload: base.clone(),
        options: LsPostOptions::default(),
    }];
    let push = |name: &'static str, payload: Value, options: LsPostOptions, variants: &mut Vec<DoctorVariant>| {
        if !variants.iter().any(|v| same_variant(v, &payload, &options)) {
            variants.push(DoctorVariant { name, payload, options });
        }
    };

    // db1 SEM sync_params (contraste diagnóstico com o baseline de
    // produção com mailbox, confirmado live). Deduplicado quando o
    // baseline já omite (sem mailbox extraído).
    push(
        "sync_params-omitted",
        with_payload_mutation(&base, |m| {
            m.remove("sync_params");
        }),
        LsPostOptions::default(),
        &mut variants,
    );

    // sync_params forçado por canal (sempre string JSON, nunca objeto).
    // Com mailbox extraído, a variante mailbox duplica o baseline e o
    // push a deduplica — fica só quando difere (ex.: nunca aqui).
    if let Some(mb) = channels.mailbox.as_deref() {
        push(
            "sync_params-mailbox",
            with_payload_mutation(&base, |m| {
                m.insert("sync_params".into(), Value::String(mb.to_string()));
            }),
            LsPostOptions::default(),
            &mut variants,
        );
    }
    if let Some(ct) = channels.contact.as_deref() {
        push(
            "sync_params-contact",
            with_payload_mutation(&base, |m| {
                m.insert("sync_params".into(), Value::String(ct.to_string()));
            }),
            LsPostOptions::default(),
            &mut variants,
        );
    }
    if let Some(ee) = channels.e2ee.as_deref() {
        push(
            "sync_params-e2ee",
            with_payload_mutation(&base, |m| {
                m.insert("sync_params".into(), Value::String(ee.to_string()));
            }),
            LsPostOptions::default(),
            &mut variants,
        );
    }
    // Sem canal mailbox extraído: sonda o fallback locale histórico
    // (string) como forma alternativa ao baseline sem sync_params.
    if channels.mailbox.is_none() {
        push(
            "sync_params-locale",
            with_payload_mutation(&base, |m| {
                m.insert(
                    "sync_params".into(),
                    Value::String("{\"locale\":\"en_US\"}".into()),
                );
            }),
            LsPostOptions::default(),
            &mut variants,
        );
    }

    // version=0 só é variante distinta se o baseline usa o VersionID real.
    if schema_version.unwrap_or(0) != 0 {
        push(
            "version-zero",
            with_payload_mutation(&base, |m| {
                m.insert("version".into(), json!(0));
            }),
            LsPostOptions::default(),
            &mut variants,
        );
    }
    push(
        "version-omitted",
        with_payload_mutation(&base, |m| {
            m.remove("version");
        }),
        LsPostOptions::default(),
        &mut variants,
    );

    push(
        "cursor-omitted",
        with_payload_mutation(&base, |m| {
            m.remove("last_applied_cursor");
        }),
        LsPostOptions::default(),
        &mut variants,
    );

    push(
        "origin-messenger",
        base.clone(),
        LsPostOptions {
            origin_override: Some("https://www.messenger.com".into()),
            ..Default::default()
        },
        &mut variants,
    );

    variants
}

/// Resultado imprimível de um POST do doctor (já sanitizado).
struct VariantOutcome {
    http: Option<u16>,
    calls: usize,
    error: Option<String>,
}

fn post_variant(app: &Arc<App>, variant: &DoctorVariant) -> VariantOutcome {
    match app.post_ls_raw(1, variant.payload.clone(), "/messages/", &variant.options) {
        Ok(raw) => {
            let error = if raw.session_expired {
                Some("SESSION_EXPIRED".to_string())
            } else {
                raw.error_message
                    .map(|m| sanitize_error_text(&m))
                    .filter(|m| !m.is_empty())
            };
            VariantOutcome {
                http: Some(raw.http_status),
                calls: raw.calls.len(),
                error,
            }
        }
        Err(e) => VariantOutcome {
            http: None,
            calls: 0,
            error: Some(sanitize_error_text(&e.message))
                .filter(|m| !m.is_empty()),
        },
    }
}

/// Corre o diagnóstico contra a sessão já carregada em `app`
/// (cookie.txt lido por `App::new`, nunca impresso). Devolve o
/// código de saída do processo: 0 = diagnóstico correu (mesmo que
/// todas as variantes falhem na GraphQL), 2 = sem sessão/bootstrap.
pub fn run(app: &Arc<App>) -> i32 {
    println!("[doctor] MESSENGER_DOCTOR ativo — diagnóstico dev-only (sem polling, sem HTTP/stdio, sem envio)");
    let has_cookie = app.inner.lock().map(|g| !g.cookie.is_empty()).unwrap_or(false);
    if !has_cookie {
        println!("[doctor] cookie_present=false — sessão ausente/inválida em cookie.txt; nada a testar");
        return 2;
    }

    let boot = app.doctor_bootstrap();
    let channel_names = boot.sync_params_channels.present_names();
    let channels_txt = if channel_names.is_empty() {
        "none".to_string()
    } else {
        channel_names.join(",")
    };
    println!(
        "[doctor] bootstrap cookie_present={} fb_dtsg_present={} lsd_present={} jar_present={} device_id_present={} user_id_present={} login_page={} version_present={} sync_params_channels={} datr_present={} cookie_count={}",
        boot.cookie_present,
        boot.fb_dtsg_present,
        boot.lsd_present,
        boot.jar_present,
        boot.device_id_present,
        boot.user_id_present,
        boot.login_page,
        boot.version_present,
        channels_txt,
        boot.datr_present,
        boot.cookie_count,
    );
    if !boot.bootstrap_ok || boot.login_page {
        // Snapshot booleano já impresso acima; sem sessão válida não
        // há variantes úteis a correr (poupa POSTs contra um login).
        let status_txt = boot
            .bootstrap_error_status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "-".to_string());
        let err_txt = boot.bootstrap_error.as_deref().unwrap_or("-");
        println!(
            "[doctor] bootstrap_falhou=true bridge_status={} erro={} — variantes omitidas (sessão não autenticada ou bootstrap falhou)",
            status_txt, err_txt
        );
        return 2;
    }

    let variants = build_doctor_variants(boot.schema_version, &boot.sync_params_channels);
    println!(
        "[doctor] variantes={} (sequencial, máx. {} pedidos; para na 1.ª com calls)",
        variants.len(),
        variants.len()
    );
    let mut first_with_calls: Option<&str> = None;
    for variant in &variants {
        let out = post_variant(app, variant);
        let http_txt = out
            .http
            .map(|s| s.to_string())
            .unwrap_or_else(|| "-".to_string());
        let err_txt = out.error.as_deref().unwrap_or("-");
        println!(
            "[doctor] variant={} http={} calls={} error={}",
            variant.name, http_txt, out.calls, err_txt
        );
        if out.calls > 0 {
            first_with_calls = Some(variant.name);
            break;
        }
    }
    match first_with_calls {
        Some(name) => {
            println!("[doctor] primeira_variante_com_calls={name} — diagnóstico parado aqui");
        }
        None => {
            println!("[doctor] primeira_variante_com_calls=nenhuma — nenhuma variante devolveu calls");
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channels(
        mailbox: Option<&str>,
        contact: Option<&str>,
        e2ee: Option<&str>,
    ) -> SyncParamsChannels {
        SyncParamsChannels {
            mailbox: mailbox.map(str::to_string),
            contact: contact.map(str::to_string),
            e2ee: e2ee.map(str::to_string),
        }
    }

    fn names(variants: &[DoctorVariant]) -> Vec<&str> {
        variants.iter().map(|v| v.name).collect()
    }

    fn get<'a>(variants: &'a [DoctorVariant], name: &str) -> &'a DoctorVariant {
        variants
            .iter()
            .find(|v| v.name == name)
            .unwrap_or_else(|| panic!("variante {name} em falta"))
    }

    #[test]
    fn variantes_limitadas_e_baseline_fiel() {
        let ch = channels(Some("mb"), Some("ct"), Some("ee"));
        let variants = build_doctor_variants(Some(12345), &ch);
        assert!(variants.len() <= 10, "máx ~10 pedidos: {}", variants.len());
        // baseline(+mailbox) + omitted + contact + e2ee + version-zero +
        // version-omitted + cursor-omitted + origin = 8 (mailbox dedupado).
        assert_eq!(variants.len(), 8);
        assert_eq!(variants[0].name, "baseline");
        let base = &variants[0].payload;
        assert_eq!(base["database"], 1);
        assert_eq!(base["epoch_id"], 0);
        assert!(base["epoch_id"].is_number());
        assert_eq!(base["version"], 12345);
        assert_eq!(base["last_applied_cursor"], Value::Null);
        // Baseline = produção: SEM failure_count, COM sync_params mailbox
        // (string) quando o canal existe. A omissão é variante separada.
        assert!(base.get("failure_count").is_none());
        assert_eq!(base["sync_params"], json!("mb"));
        assert!(base["sync_params"].is_string());
        let omitted = get(&variants, "sync_params-omitted");
        assert!(omitted.payload.get("sync_params").is_none());
        assert_eq!(omitted.payload["database"], 1);
        assert_eq!(omitted.payload["version"], 12345);
        assert!(variants.iter().all(|v| v.name != "sync_params-mailbox"));
        assert!(variants.iter().all(|v| v.payload.get("failure_count").is_none()));
        assert!(!variants[0].options.payload_as_object);
        assert!(!variants[0].options.request_type_as_string);
        assert!(variants[0].options.origin_override.is_none());
        let mut sorted = names(&variants);
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), variants.len(), "nomes únicos");
    }

    #[test]
    fn baseline_usa_mailbox_e_forca_contact_como_string() {
        let ch = channels(Some("mb-str"), Some("ct-str"), None);
        let variants = build_doctor_variants(Some(7), &ch);
        assert!(variants.len() <= 10);
        // Produção (baseline) já é db1 com mailbox; a variante mailbox
        // separada duplicaria o payload e é deduplicada.
        assert_eq!(variants[0].payload["sync_params"], json!("mb-str"));
        assert!(variants[0].payload["sync_params"].is_string());
        assert!(variants.iter().all(|v| v.name != "sync_params-mailbox"));
        assert!(get(&variants, "sync_params-omitted").payload.get("sync_params").is_none());
        let ct = get(&variants, "sync_params-contact");
        assert_eq!(ct.payload["sync_params"], json!("ct-str"));
        assert!(ct.payload["sync_params"].is_string());
        // Formas desmentidas pela referência não existem como variantes.
        assert!(variants.iter().all(|v| v.name != "sync_params-object"));
        assert!(variants.iter().all(|v| v.name != "sync_params-string"));
        assert!(variants.iter().all(|v| v.name != "sync_params-locale"));
        assert!(variants.iter().all(|v| v.name != "sync_params-e2ee"));
    }

    #[test]
    fn canais_ausentes_baseline_omite_e_locale_e_sonda() {
        let variants = build_doctor_variants(None, &SyncParamsChannels::default());
        assert!(variants.len() <= 10);
        // Sem mailbox extraído a produção omite sync_params no baseline;
        // version 0 só como sonda do doctor (o sync normal recusa-a com
        // LS_VERSION_NOT_FOUND). A variante omitted duplicaria o baseline
        // e é deduplicada; a locale fica como sonda alternativa.
        assert!(variants[0].payload.get("sync_params").is_none());
        assert!(variants.iter().all(|x| x.name != "sync_params-omitted"));
        assert_eq!(variants[0].payload["version"], 0);
        let locale = get(&variants, "sync_params-locale");
        assert_eq!(locale.payload["sync_params"], json!("{\"locale\":\"en_US\"}"));
        assert!(locale.payload["sync_params"].is_string());
        assert!(variants.iter().all(|x| x.name != "sync_params-mailbox"));
        assert!(variants.iter().all(|x| x.name != "sync_params-contact"));
        // Sem schema extraído: version-zero duplicaria o baseline -> omitida.
        assert!(variants.iter().all(|x| x.name != "version-zero"));
    }

    #[test]
    fn canais_iguais_sao_deduplicados() {
        let ch = channels(Some("same"), Some("same"), Some("same"));
        let variants = build_doctor_variants(Some(5), &ch);
        // Baseline já leva a string nos três canais iguais: mailbox,
        // contact e e2ee forçados duplicam o payload e são deduplicados
        // (as restantes que retêm a chave são mutações de outra dimensão:
        // version-*, cursor-omitted, origin-messenger).
        assert_eq!(variants[0].name, "baseline");
        assert_eq!(variants[0].payload["sync_params"], json!("same"));
        for forced_name in ["sync_params-mailbox", "sync_params-contact", "sync_params-e2ee"] {
            assert!(
                variants.iter().all(|v| v.name != forced_name),
                "{forced_name} deduplicado contra o baseline"
            );
        }
        assert!(get(&variants, "sync_params-omitted").payload.get("sync_params").is_none());
    }

    #[test]
    fn variantes_de_forma_e_omissao() {
        let ch = channels(Some("mb"), None, None);
        let variants = build_doctor_variants(Some(99), &ch);
        assert!(variants.len() <= 10);
        // Baseline de produção com mailbox; omitted remove só essa chave.
        assert_eq!(variants[0].payload["sync_params"], json!("mb"));
        let om = get(&variants, "sync_params-omitted");
        assert!(om.payload.get("sync_params").is_none());
        assert_eq!(om.payload["version"], 99);
        // version zero e omitida.
        assert_eq!(get(&variants, "version-zero").payload["version"], 0);
        assert!(get(&variants, "version-omitted").payload.get("version").is_none());
        // cursor omitido (só last_applied_cursor; nunca há failure_count).
        let co = get(&variants, "cursor-omitted");
        assert!(co.payload.get("last_applied_cursor").is_none());
        assert!(co.payload.get("failure_count").is_none());
        assert_eq!(co.payload["database"], 1);
        assert_eq!(co.payload["version"], 99);
        // Origin/Referer em messenger.com (host do POST não muda).
        let om = get(&variants, "origin-messenger");
        assert_eq!(om.options.origin_override.as_deref(), Some("https://www.messenger.com"));
        assert_eq!(om.payload, variants[0].payload);
        // Nenhuma variante liga as flags de forma desmentidas.
        for v in &variants {
            assert!(!v.options.payload_as_object, "{}", v.name);
            assert!(!v.options.request_type_as_string, "{}", v.name);
            if v.name != "origin-messenger" {
                assert!(v.options.origin_override.is_none(), "{}", v.name);
            }
        }
    }
}
