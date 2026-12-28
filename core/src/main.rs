use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;

mod api;
mod claude;
mod codex;
mod compact;
mod config;
mod engine;
mod local;
mod memory;
mod nodes;
mod prompt;
mod provider;
mod server;
mod skills;
mod store;
mod tools;
mod web;
mod when;

const USAGE: &str = "hermod-core [--home DIR] COMMAND
  serve                          run the core
  trust ui|node NAME FINGERPRINT allow a key
  fingerprint                    the core's own
  login codex                    sign in to a ChatGPT plan";

pub fn checked_fingerprint(f: &str) -> Result<String> {
    ensure!(f.len() == 64 && f.bytes().all(|b| b.is_ascii_hexdigit()), "a fingerprint is 64 hexadecimal digits");
    Ok(f.to_lowercase())
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut home = PathBuf::from(std::env::var("HOME")?).join(".hermod");
    if args.first().is_some_and(|a| a == "--home") {
        ensure!(args.len() > 1, USAGE);
        home = args.drain(..2).nth(1).unwrap().into();
    }
    std::fs::create_dir_all(&home)?;
    let database = home.join("hermod.db");
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["serve"] => {
            tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_env("HERMOD_LOG").unwrap_or_else(|_| "info".into())).with_ansi(false).init();
            let lock = std::fs::File::create(home.join("lock"))?;
            lock.try_lock().ok().context("another hermod-core uses this folder")?; // two would run every chat twice
            let config = config::Config::load(&home.join("hermod.yaml"), &home.join("secrets.yaml"))?;
            let engine = engine::Engine::new(store::Store::open(&database)?, nodes::Nodes::default(), config);
            engine.resume().await?;
            server::serve(engine, &home).await
        }
        ["trust", role @ ("ui" | "node"), name, fingerprint] => {
            store::Store::open(&database)?.trust(role, name, &checked_fingerprint(fingerprint)?).await
        }
        ["fingerprint"] => { println!("{}", server::fingerprint(&server::identity(&home)?.0)); Ok(()) }
        ["login", "codex"] => {
            // The configuration may name other addresses; without one, the usual ones will do.
            let set = config::Config::load(&home.join("hermod.yaml"), &home.join("secrets.yaml")).ok().and_then(|c| c.providers.into_values().find_map(|p| match p { config::Provider::Codex(c) => Some(c), _ => None }));
            codex::sign_in(&set.unwrap_or(config::Codex { base_url: config::codex_url(), auth_url: config::codex_auth(), file: home.join("codex.json"), seen: Default::default() })).await
        }
        ["inert-mcp", tools] => claude::inert_mcp(tools), // for `claude` itself, see claude.rs
        _ => bail!(USAGE),
    }
}
