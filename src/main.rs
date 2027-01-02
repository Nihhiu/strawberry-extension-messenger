// Strawberry — bridge Messenger sobre a web, em Rust: sidecar
// binário standalone (stdio + HTTP).
//
// Estado: EXPERIMENTAL e não-oficial. O upstream é o protocolo
// LightSpeed (GraphQL) do Messenger web, reimplementado em Rust
// (messenger.rs + ls.rs); sem sessão guardada, nada é inventado:
// conversations/messages servem o que o sync trouxer. O cliente de
// rede vive isolado em messenger.rs; o cookie vive apenas em
// SESSION_DIR (fora da app).
#![allow(dead_code)]

mod config;
mod dispatch;
mod doctor;
mod error;
mod http;
mod ls;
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

    // Diagnóstico dev-only (MESSENGER_DOCTOR): corre variantes do 1.º
    // sync contra a sessão existente e sai — sem polling, sem
    // servidor HTTP/stdio, sem tocar no protocolo bridge/1.7.
    if app.config.doctor {
        std::process::exit(doctor::run(&app));
    }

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
        eprintln!("[messenger] bridge em http://127.0.0.1:{port}");
        http::run(app);
    }
}
