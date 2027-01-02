use std::fmt;

#[derive(Debug, Clone)]
pub struct BridgeError {
    pub status: u16,
    pub message: String,
}

impl BridgeError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        BridgeError {
            status,
            message: message.into(),
        }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(message, 400)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(message, 404)
    }
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self::new(message, 501)
    }
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new(message, 502)
    }
    /// Sessão rejeitada pelo upstream (padrão IG): 502 com marcador
    /// SESSION_EXPIRED no texto para a app distinguir de erro genérico.
    pub fn session_expired(status: u16) -> Self {
        Self::bad_gateway(format!(
            "SESSION_EXPIRED: sessão do Messenger rejeitada ({status}) — cookie expirado ou checkpoint pendente; importa um cookie novo do browser"
        ))
    }
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for BridgeError {}

pub type BridgeResult<T> = Result<T, BridgeError>;

impl From<std::io::Error> for BridgeError {
    fn from(e: std::io::Error) -> Self {
        BridgeError::new(e.to_string(), 500)
    }
}
