//! NightOwl backend: sessions, durable storage, context budgeting, provider
//! discovery and streaming, served to the terminal UI as JSON-RPC over stdio.

mod chat;
mod config;
mod context;
mod controller;
mod paths;
mod portable;
mod registry;
mod server;
mod settings;
mod store;
#[cfg(test)]
mod testutil;
mod types;
mod urls;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("nightowl-backend {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("serve") | None => {}
        Some(other) => {
            eprintln!("nightowl-backend: unknown argument {other:?}. This program is started by NightOwl; run `nightowl` instead.");
            std::process::exit(2);
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    if let Err(error) = runtime.block_on(server::serve(config::process_env())) {
        eprintln!("nightowl-backend: {error}");
        std::process::exit(1);
    }
}
