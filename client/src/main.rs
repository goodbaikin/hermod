use crate::{calls::{Allow, Calls}, pb::{CallId, Empty, Heard, Machine, RecordInput, RunEvent, RunRequest, TerminalInput, TerminalOutput, node_server::{Node, NodeServer}}};
use anyhow::{Context, Result, bail, ensure};
use std::{path::{Path, PathBuf}, pin::Pin, sync::{Arc, atomic::{AtomicBool, Ordering}}, task, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite, ReadBuf}, sync::mpsc};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tonic::{Request, Response, Status, Streaming};

mod audio;
mod browser;
mod calls;
mod desktop;
mod exec;
mod link;
mod lsp;
mod own;
mod patch;
mod picture;
mod search;
mod terminal;
mod text;
#[cfg(windows)]
mod tray;

pub mod pb {
    tonic::include_proto!("hermod.node.v1");
}

const USAGE: &str = "hermod-client [--home DIR] COMMAND
  join HOST:PORT CORE_FINGERPRINT   set the core this machine works for, and show this machine's own fingerprint
  run                               connect and work, for ever
  tray [--admin]                    on Windows: the same without a window, behind an icon; the log goes to client.log";

pub fn home() -> PathBuf { std::env::home_dir().unwrap_or_else(|| "/".into()) }

/// Relative paths and ~ start at `base`, wherever the client was started.
pub fn place(path: &str, base: &Path) -> PathBuf {
    let path = match path.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with(['/', '\\']) => home().join(&rest[1..]),
        _ => base.join(path),
    };
    path.components().collect() // one kind of slash on Windows
}

/// client.yaml, which only this machine's owner changes.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    core: String,
    fingerprint: String,
    #[serde(default = "usual")]
    allow: Vec<Allow>,
    /// What models should know about this machine, such as programs that only it has.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    notes: String,
    /// Settings for language servers, by project folder.
    #[serde(default, skip_serializing_if = "lsp::Projects::is_empty")]
    projects: lsp::Projects,
    /// Where the browser extension connects; 0 for not at all.
    #[serde(default = "browser_port")]
    browser_port: u16,
    /// The browser for pages that need no login, with its arguments. Found by itself, unless given: Chromium, Chrome or Edge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    own_browser: Vec<String>,
    /// The program that sees and moves windows.
    #[serde(default = "desktop_driver")]
    desktop_driver: String,
}
fn desktop_driver() -> String { "cua-driver".into() }
fn browser_port() -> u16 { browser::PORT }
/// But not the desktop and the microphone: those are for the owner to add.
fn usual() -> Vec<Allow> { vec![Allow::Terminal, Allow::Files, Allow::Browser] }

struct Service(Arc<Calls>, Arc<terminal::Terminals>, Arc<audio::Audio>, Arc<str>);

#[tonic::async_trait]
impl Node for Service {
    type RunStream = ReceiverStream<Result<RunEvent, Status>>;
    async fn run(&self, r: Request<RunRequest>) -> Result<Response<Self::RunStream>, Status> {
        let (tx, rx) = mpsc::channel(16);
        self.0.run(r.into_inner(), tx).map_err(|e| Status::invalid_argument(format!("{e:#}")))?;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
    type TerminalStream = ReceiverStream<Result<TerminalOutput, Status>>;
    async fn terminal(&self, r: Request<Streaming<TerminalInput>>) -> Result<Response<Self::TerminalStream>, Status> {
        if !self.0.allows(Allow::Terminal) { return Err(Status::permission_denied("this machine does not allow a terminal")) }
        let (tx, rx) = mpsc::channel(64);
        let all = self.1.clone();
        tokio::spawn(async move { if let Err(e) = all.serve(r.into_inner(), tx.clone()).await { let _ = tx.send(Err(Status::failed_precondition(format!("{e:#}")))).await; } });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
    type RecordStream = ReceiverStream<Result<Heard, Status>>;
    async fn record(&self, r: Request<Streaming<RecordInput>>) -> Result<Response<Self::RecordStream>, Status> {
        if !self.0.allows(Allow::Audio) { return Err(Status::permission_denied("this machine does not allow recording")) }
        let (tx, rx) = mpsc::channel(8);
        let audio = self.2.clone();
        tokio::spawn(async move { if let Err(e) = audio.serve(r.into_inner(), tx.clone()).await { let _ = tx.send(Err(Status::failed_precondition(format!("{e:#}")))).await; } });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
    async fn about(&self, _: Request<Empty>) -> Result<Response<Machine>, Status> {
        Ok(Response::new(Machine { version: env!("CARGO_PKG_VERSION").into(), os: std::env::consts::OS.into(), allow: self.0.allowed(), notes: self.3.to_string(), own_browser: self.0.own_browser() }))
    }
    async fn cancel(&self, r: Request<CallId>) -> Result<Response<Empty>, Status> { self.0.cancel(&r.into_inner().call_id); Ok(Response::new(Empty {})) }
    async fn release(&self, r: Request<CallId>) -> Result<Response<Empty>, Status> { self.0.release(&r.into_inner().call_id); Ok(Response::new(Empty {})) }
}

/// A connection we opened, served as if it had been accepted. Tells when it is over.
struct Opened<T>(T, #[allow(dead_code)] mpsc::Sender<()>);
impl<T> tonic::transport::server::Connected for Opened<T> { type ConnectInfo = (); fn connect_info(&self) {} }
impl<T: AsyncRead + Unpin> AsyncRead for Opened<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>, b: &mut ReadBuf<'_>) -> task::Poll<std::io::Result<()>> { Pin::new(&mut self.0).poll_read(cx, b) }
}
impl<T: AsyncWrite + Unpin> AsyncWrite for Opened<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>, b: &[u8]) -> task::Poll<std::io::Result<usize>> { Pin::new(&mut self.0).poll_write(cx, b) }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> task::Poll<std::io::Result<()>> { Pin::new(&mut self.0).poll_flush(cx) }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> task::Poll<std::io::Result<()>> { Pin::new(&mut self.0).poll_shutdown(cx) }
}

fn config(home: &Path) -> Result<Config> {
    let file = home.join("client.yaml");
    serde_yaml_ng::from_str(&std::fs::read_to_string(&file).with_context(|| format!("no {}; run hermod-client join first", file.display()))?).with_context(|| format!("in {}", file.display()))
}

/// Only one client may use a folder. One that is just ending gets `patience`.
async fn only_one(home: &Path, patience: Duration) -> Result<std::fs::File> {
    let lock = std::fs::File::create(home.join("lock"))?;
    let until = tokio::time::Instant::now() + patience;
    while lock.try_lock().is_err() {
        ensure!(tokio::time::Instant::now() < until, "another hermod-client uses this folder");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(lock)
}

/// Serve the core until `end`.
async fn work(home: &Path, c: Config, connected: Arc<AtomicBool>, end: impl Future) -> Result<()> {
    let browser = browser::Browser::start(if c.allow.contains(&Allow::Browser) { c.browser_port } else { 0 }, &c.own_browser);
    let notes: Arc<str> = c.notes.into();
    let calls = Calls::open(home, c.allow, c.projects, browser, desktop::Desktop::new(c.desktop_driver))?;
    let (terminals, audio) = (Arc::new(terminal::Terminals::default()), audio::Audio::new());
    let connect = async {
        let mut wait = Duration::from_millis(200);
        let mut problem = String::new(); // told once, not every second for as long as the core is away
        loop {
            match link::connect(home, &c.core, &c.fingerprint).await {
                Ok(tls) => {
                    tracing::info!("connected to {}", c.core);
                    connected.store(true, Ordering::Relaxed);
                    problem.clear();
                    wait = Duration::from_millis(200);
                    let (alive, mut over) = mpsc::channel(1);
                    let once = tokio_stream::once(Ok::<_, std::io::Error>(Opened(tls, alive))).chain(tokio_stream::pending());
                    tokio::select! {
                        r = tonic::transport::Server::builder().http2_keepalive_interval(Some(Duration::from_secs(15))).http2_keepalive_timeout(Some(Duration::from_secs(10)))
                            .add_service(NodeServer::new(Service(calls.clone(), terminals.clone(), audio.clone(), notes.clone())).max_decoding_message_size(64 << 20)).serve_with_incoming(once) => tracing::warn!("{r:?}"),
                        _ = over.recv() => tracing::info!("disconnected"),
                    }
                    connected.store(false, Ordering::Relaxed);
                }
                Err(e) => { let now = format!("{e:#}"); if now != problem { tracing::info!("cannot connect to {}: {now}", c.core); problem = now } }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(1));
        }
    };
    tokio::select! { _ = connect => {}, _ = end => { tracing::info!("stopping"); terminals.close(); audio.close(); calls.close().await } }
    Ok(())
}

fn level() -> tracing_subscriber::EnvFilter { tracing_subscriber::EnvFilter::try_from_env("HERMOD_LOG").unwrap_or_else(|_| "info".into()) }

#[cfg(windows)]
async fn in_the_tray(home: &Path) -> Result<()> {
    let log = home.join("client.log");
    // One that is restarting still writes there. And a second one ends here, without a word: the first has the icon.
    let lock = only_one(home, Duration::from_secs(10)).await?;
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > 5 << 20) { let _ = std::fs::rename(&log, home.join("client.old.log")); }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(&log)?;
    tracing_subscriber::fmt().with_env_filter(level()).with_ansi(false).with_writer(std::sync::Mutex::new(file)).init();
    std::panic::set_hook(Box::new(|p| tracing::error!("{p}")));
    let connected = Arc::new(AtomicBool::new(false));
    let c = config(home);
    let mut wishes = tray::show(c.as_ref().map_or(String::new(), |c| c.core.clone()), &log, connected.clone());
    let mut wish = None;
    let result = async {
        let c = c?;
        work(home, c, connected, async { wish = wishes.recv().await }).await
    }.await;
    if let Err(e) = &result {
        // The icon stays, so that the user can find the log.
        tracing::error!("{e:#}");
        wish = wishes.recv().await;
    }
    drop(lock);
    if wish == Some(tray::Wish::Restart) { tray::relaunch(home, false)? }
    Ok(())
}

#[cfg(unix)]
async fn asked_to_end() {
    use tokio::signal::unix::{SignalKind, signal};
    let (mut a, mut b) = (signal(SignalKind::terminate()).unwrap(), signal(SignalKind::interrupt()).unwrap());
    tokio::select! { _ = a.recv() => {}, _ = b.recv() => {} }
}
#[cfg(windows)]
async fn asked_to_end() { let _ = tokio::signal::ctrl_c().await; }

#[tokio::main]
async fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut folder = home().join(".hermod").join("client");
    if args.first().is_some_and(|a| a == "--home") {
        ensure!(args.len() > 1, USAGE);
        folder = args.drain(..2).nth(1).unwrap().into();
    }
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["join", core, fingerprint] => {
            ensure!(core.contains(':'), "the core is HOST:PORT");
            ensure!(fingerprint.len() == 64 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()), "a fingerprint is 64 hexadecimal digits");
            let mine = link::identity(&folder)?.2;
            let config = Config { core: core.into(), fingerprint: fingerprint.to_lowercase(), allow: usual(), notes: String::new(), projects: Default::default(), browser_port: browser::PORT, own_browser: vec![], desktop_driver: desktop_driver() };
            std::fs::write(folder.join("client.yaml"), serde_yaml_ng::to_string(&config)?)?;
            println!("{mine}");
            Ok(())
        }
        ["run"] => {
            tracing_subscriber::fmt().with_env_filter(level()).with_ansi(false).init();
            let c = config(&folder)?;
            let _lock = only_one(&folder, Duration::ZERO).await?;
            work(&folder, c, Default::default(), asked_to_end()).await
        }
        #[cfg(windows)]
        ["tray", ref options @ ..] => match options {
            [] | ["--admin"] => Ok(tray::relaunch(&folder, !options.is_empty())?),
            ["--here"] => in_the_tray(&folder).await,
            _ => bail!(USAGE),
        },
        _ => bail!(USAGE),
    }
}
