// Strawberry — bridge Messenger (spike) sobre a web, em Rust: sidecar
// binário standalone (stdio + HTTP).
//
// Estado: SPIKE / EXPERIMENTAL e não-oficial, upstream NÃO validado.
// O que este porte prova: o fluxo completo de extensão (importar cookie ->
// persistir sessão local -> estado de login -> remoção limpa) com paridade
// comportamental face ao antigo server.mjs, por uma fração da memória
// (sem runtime V8). send/edit/react devolvem 501 honesto até existir um
// cliente upstream testado contra a API real do Messenger (ver
// messenger.rs e o README). O cliente de rede vive isolado em
// messenger.rs; a cookie vive apenas em SESSION_DIR (fora da app).
// Helpers de normalização e campos de estado pensados para as Fases 2-3
// (upstream real) ainda não têm chamadores no spike — sem isto o build
// afoga-se em dead_code em vez de mostrar avisos reais.
#![allow(dead_code)]

mod config;
mod dispatch;
mod error;
mod http;
mod messenger;
mod normalize;
mod state;
mod stdio;

use std::sync::Arc;
use std::time::Duration;

fn main() {
    let config = config::Config::from_env();
    let stdio_mode = config.stdio;
    let poll_ms = config.poll_ms;
    let port = config.port;
    let app = state::App::new(config);

    if poll_ms > 0 {
        let app_poll = Arc::clone(&app);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(poll_ms));
            let _ = app_poll.sync_now();
        });
    }

    if stdio_mode {
        stdio::run(app);
    } else {
        eprintln!("[messenger] spike em http://127.0.0.1:{port} (sem upstream validado)");
        http::run(app);
    }
}
