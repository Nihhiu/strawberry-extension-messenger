use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    pub api_base: String,
    pub session_dir: PathBuf,
    pub poll_ms: u64,
    pub stdio: bool,
    pub bridge_token: Option<String>,
    /// Modo de diagnóstico dev-only (env `MESSENGER_DOCTOR`): ver
    /// `doctor.rs`. Nunca muda o protocolo `bridge/1.7`.
    pub doctor: bool,
}

/// `MESSENGER_DOCTOR`: só valores afirmativos explícitos ligam o modo
/// (default desligado — caminho normal da bridge intacto).
fn parse_doctor_flag(raw: Option<&str>) -> bool {
    match raw {
        Some(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        None => false,
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

impl Config {
    pub fn from_env() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let session_dir = env_nonempty("STRAWBERRY_SESSION_DIR")
            .or_else(|| env_nonempty("MESSENGER_SESSION_DIR"))
            .map(PathBuf::from)
            .unwrap_or_else(|| exe_dir.join("session"));
        // Node: Number(env ?? 60_000); um valor não-numérico dá NaN e o
        // `NaN > 0` é falso (poll desligado). Aqui parse falhado = 0.
        let poll_ms = match std::env::var("MESSENGER_POLL_MS") {
            Err(_) => 60_000,
            Ok(v) => v.trim().parse::<u64>().unwrap_or(0),
        };
        Config {
            port: std::env::var("PORT")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(8794),
            api_base: env_nonempty("MESSENGER_API_BASE")
                .unwrap_or_else(|| "https://www.facebook.com".to_string())
                .trim_end_matches('/')
                .to_string(),
            session_dir,
            poll_ms,
            stdio: std::env::var("STRAWBERRY_TRANSPORT")
                .map(|v| v == "stdio")
                .unwrap_or(false),
            bridge_token: env_nonempty("STRAWBERRY_BRIDGE_TOKEN"),
            doctor: parse_doctor_flag(std::env::var("MESSENGER_DOCTOR").ok().as_deref()),
        }
    }

    pub fn cookie_file(&self) -> PathBuf {
        self.session_dir.join("cookie.txt")
    }
}

#[cfg(test)]
mod tests {
    use super::parse_doctor_flag;

    #[test]
    fn doctor_so_liga_com_valor_afirmativo() {
        assert!(!parse_doctor_flag(None));
        assert!(!parse_doctor_flag(Some("")));
        assert!(!parse_doctor_flag(Some("0")));
        assert!(!parse_doctor_flag(Some("false")));
        assert!(parse_doctor_flag(Some("1")));
        assert!(parse_doctor_flag(Some(" true ")));
        assert!(parse_doctor_flag(Some("YES")));
    }
}
