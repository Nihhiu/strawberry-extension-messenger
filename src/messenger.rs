// Cliente do upstream do Messenger — isolado de propósito: se a API
// mudar (ou for finalmente validada), troca-se só aqui.
//
// Estado atual (Fase 0 do plano por fazer): NÃO há endpoint de inbox/
// threads/send validado — só a validação leve histórica do spike Node
// (`fetch(API_BASE + "/")` com o Cookie importado; falha só ≥500/rede).
// `sync_now` é, por isso, um no-op honesto: o poll de 60 s existe para
// paridade estrutural com o Instagram e não deve inventar conversas.
use crate::error::{BridgeError, BridgeResult};
use crate::state::App;
use std::sync::Arc;

const USER_AGENT: &str = "Mozilla/5.0 StrawberryBridge/0.1";

impl App {
    /// Validação leve do cookie candidato contra a base configurada.
    /// Paridade com o spike Node: `redirect: "manual"` (não seguimos
    /// redirects — um 3xx é resposta, não erro); erro só em ≥500 ou
    /// falha de rede, sempre 502 com a mensagem histórica.
    pub fn validate_cookie(&self, cookie: &str) -> BridgeResult<()> {
        let url = format!("{}/", self.config.api_base);
        // Cliente descartável só para este pedido raro (login): a policy
        // de redirect é do Client, não do RequestBuilder, no reqwest.
        let client = match reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            // Sem isto, uma base a enrolar (stall) pendura o authCookie
            // para sempre — o fetch do Node tinha a mesma falha.
            .timeout(std::time::Duration::from_secs(15))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return Err(BridgeError::bad_gateway(format!(
                    "não foi possível contactar a base do Messenger: {e}"
                )))
            }
        };
        let res = client
            .request(reqwest::Method::GET, &url)
            .header("Cookie", cookie)
            .header("User-Agent", USER_AGENT)
            .send();
        match res {
            Ok(r) if r.status().as_u16() < 500 => Ok(()),
            Ok(r) => Err(BridgeError::bad_gateway(format!(
                "não foi possível contactar a base do Messenger: HTTP {}",
                r.status().as_u16()
            ))),
            Err(e) => Err(BridgeError::bad_gateway(format!(
                "não foi possível contactar a base do Messenger: {e}"
            ))),
        }
    }

    pub fn sync_now(self: &Arc<Self>) -> BridgeResult<()> {
        let _ = self.inner.lock().unwrap().syncing;
        // Sem upstream validado (Fase 0): nada a sincronizar ainda.
        // Quando o cliente real existir, entra aqui o mesmo padrão do
        // Instagram — inbox -> threads, fetch de thread alterada, dedup
        // por id, teto de 100 msgs/thread, broadcast só pós-first_sync.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_base(api_base: &str) -> Arc<App> {
        let cfg = crate::config::Config {
            port: 0,
            api_base: api_base.to_string(),
            session_dir: std::env::temp_dir(),
            poll_ms: 0,
            stdio: false,
            bridge_token: None,
        };
        App::new(cfg)
    }

    #[test]
    fn validate_cookie_rede_morta_e_502() {
        // Porta 1 de loopback: nada escuta -> erro de rede -> 502 honesto.
        let app = app_with_base("http://127.0.0.1:1");
        let err = app.validate_cookie("c_user=123; xs=fake").unwrap_err();
        assert_eq!(err.status, 502);
        assert!(err.message.contains("não foi possível contactar"));
    }
}
