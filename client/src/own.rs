//! A browser of our own for pages that need no login: Chromium, Chrome or Edge without a window, or Lightpanda. It
//! starts when it is first needed, with an empty profile, and ends when it was not used for a while.
use crate::{exec, pb::Tab};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, process::Stdio, sync::{Arc, Mutex, Weak}, time::Duration};
use tokio::{process::{Child, Command}, sync::{Notify, broadcast, mpsc, oneshot, watch}, time::{Instant, sleep, timeout}};
use tokio_tungstenite::{connect_async_with_config, tungstenite::{Message, protocol::WebSocketConfig}};

const ANSWER: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(900);

pub struct Own { command: Option<Vec<String>>, events: broadcast::Sender<(i64, String, Value)>, running: tokio::sync::Mutex<Option<Arc<Running>>>, current: Mutex<Weak<Running>> }

struct Running { to: mpsc::UnboundedSender<Message>, state: Mutex<State>, ended: watch::Sender<bool>, end: Notify, _folder: tempfile::TempDir }

#[derive(Default)]
struct State { next: u64, last: i64, waiting: HashMap<u64, oneshot::Sender<Result<Value>>>, open: Vec<Open>, used: Option<Instant>, over: bool }

struct Open { id: i64, target: String, session: String, url: String, title: String }

/// The first browser found where they usually are.
fn usual() -> Option<Vec<String>> {
    let names: &[&str] = if cfg!(windows) { &[r"C:\Program Files\Google\Chrome\Application\chrome.exe", r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe", r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"] }
        else { &["chromium", "chromium-browser", "google-chrome-stable", "google-chrome", "microsoft-edge", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"] };
    let folders: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    names.iter().find(|n| if n.contains(['/', '\\']) { PathBuf::from(n).exists() } else { folders.iter().any(|d| d.join(n).exists()) }).map(|n| vec![n.to_string()])
}

impl Own {
    pub fn new(command: &[String], events: broadcast::Sender<(i64, String, Value)>) -> Self {
        Own { command: if command.is_empty() { usual() } else { Some(command.to_vec()) }, events, running: Default::default(), current: Default::default() }
    }

    pub fn there(&self) -> bool { self.command.is_some() }

    fn now(&self) -> Option<Arc<Running>> { self.current.lock().unwrap().upgrade().filter(|r| !r.state.lock().unwrap().over) }

    pub fn tabs(&self) -> Vec<Tab> { self.now().map_or(vec![], |r| r.state.lock().unwrap().open.iter().map(|o| Tab { id: o.id, url: o.url.clone(), title: o.title.clone() }).collect()) }

    pub fn titled(&self, id: i64, title: &str) { if let Some(r) = self.now() && let Some(o) = r.state.lock().unwrap().open.iter_mut().find(|o| o.id == id) { o.title = title.into() } }

    /// Before the program ends.
    pub async fn close(&self) { if let Some(r) = self.now() { r.end.notify_one(); let _ = timeout(Duration::from_secs(5), r.ended.subscribe().wait_for(|e| *e)).await; } }

    /// An empty tab.
    pub async fn open(&self) -> Result<i64> {
        let mut running = self.running.lock().await;
        let r = match running.as_ref().filter(|r| !r.state.lock().unwrap().over) {
            Some(r) => r.clone(),
            None => {
                let r = Running::start(self.command.as_ref().context("this machine has no browser for that; own_browser in client.yaml can name one")?, self.events.clone()).await?;
                *self.current.lock().unwrap() = Arc::downgrade(&r);
                *running = Some(r.clone());
                r
            }
        };
        drop(running);
        let target = r.ask(None, "Target.createTarget", json!({"url": "about:blank"})).await?["targetId"].as_str().context("no tab")?.to_string();
        r.attach(target).await
    }

    pub async fn ask(&self, op: &str, m: Value) -> Result<Value> {
        let id = m["tabId"].as_i64().unwrap_or(0);
        let r = self.now().with_context(|| format!("tab {id} is gone: the browser it was in has ended"))?;
        let (session, target) = r.state.lock().unwrap().open.iter().find(|o| o.id == id).map(|o| (o.session.clone(), o.target.clone())).with_context(|| format!("there is no tab {id}"))?;
        match op {
            "cdp" => r.ask(Some(&session), m["method"].as_str().unwrap_or_default(), m["params"].clone()).await,
            "close" => { r.ask(None, "Target.closeTarget", json!({"targetId": target})).await?; r.state.lock().unwrap().open.retain(|o| o.id != id); Ok(json!({})) }
            _ => bail!("not for a tab of our own"),
        }
    }
}

/// Where the browser listens, once it does. Chromium writes that down; Lightpanda is told.
async fn start(command: &[String], folder: &std::path::Path) -> Result<(Child, String)> {
    let light = command.iter().any(|c| c.contains("lightpanda"));
    let mut c = Command::new(&command[0]);
    c.args(&command[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    exec::quiet(&mut c);
    // Not even a client that is killed leaves it behind.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl only sets a flag of the new process.
    unsafe { c.pre_exec(|| { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL); Ok(()) }); }
    let mut address = String::new();
    if light {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        c.args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()]);
        address = format!("ws://127.0.0.1:{port}/");
    } else {
        c.args(["--headless=new", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check", "--disable-background-networking", "--mute-audio", "--window-size=1280,900"]).arg(format!("--user-data-dir={}", folder.display())).arg("about:blank");
    }
    let mut child = c.spawn().with_context(|| format!("cannot start {}", command[0]))?;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(s) = child.try_wait()? { bail!("{} ended at once ({s})", command[0]) }
        if light { if tokio::net::TcpStream::connect(address[5..].trim_end_matches('/')).await.is_ok() { return Ok((child, address)) } }
        else if let Some((port, path)) = std::fs::read_to_string(folder.join("DevToolsActivePort")).ok().and_then(|t| { let mut l = t.lines(); Some((l.next()?.to_string(), l.next()?.to_string())) }) { return Ok((child, format!("ws://127.0.0.1:{port}{path}"))) }
        ensure!(Instant::now() < until, "{} did not start", command[0]);
        sleep(Duration::from_millis(50)).await;
    }
}

impl Running {
    async fn start(command: &[String], events: broadcast::Sender<(i64, String, Value)>) -> Result<Arc<Self>> {
        // Chromium from a snap sees neither hidden folders nor our /tmp, but this one. Another Chromium does not mind.
        let snap = crate::home().join("snap/chromium");
        let of_snap = std::path::Path::new(&command[0]).file_name().is_some_and(|n| n.to_string_lossy().starts_with("chromium")) && snap.exists();
        let place = if of_snap { snap.join("common") } else { std::env::temp_dir() };
        std::fs::create_dir_all(&place)?;
        let folder = tempfile::Builder::new().prefix("hermod-browser-").tempdir_in(place)?;
        let (mut child, address) = start(command, folder.path()).await?;
        let config = WebSocketConfig::default().max_message_size(Some(64 << 20)).max_frame_size(Some(64 << 20));
        let (ws, _) = connect_async_with_config(&address, Some(config), false).await.context("the browser did not answer")?;
        let (mut sink, mut from) = ws.split();
        let (to, mut outgoing) = mpsc::unbounded_channel();
        let me = Arc::new(Running { to, state: Mutex::new(State { used: Some(Instant::now()), ..Default::default() }), ended: watch::channel(false).0, end: Notify::new(), _folder: folder });
        tracing::info!("started a browser: {}", command[0]);
        let r = me.clone();
        tokio::spawn(async move {
            let mut look = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    Some(m) = outgoing.recv() => if sink.send(m).await.is_err() { break },
                    m = from.next() => match m {
                        Some(Ok(Message::Text(t))) => if let Ok(v) = serde_json::from_str(&t) { r.told(v, &events) },
                        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    },
                    _ = r.end.notified() => break,
                    _ = look.tick() => if r.state.lock().unwrap().used.is_some_and(|u| u.elapsed() > IDLE) { break },
                }
            }
            { let mut s = r.state.lock().unwrap(); s.over = true; s.waiting.clear(); s.open.clear(); }
            exec::kill(&mut child).await;
            let _ = child.wait().await;
            tracing::info!("the browser has ended");
            r.ended.send_replace(true);
        });
        me.ask(None, "Target.setDiscoverTargets", json!({"discover": true})).await?;
        Ok(me)
    }

    async fn ask(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.state.lock().unwrap();
            ensure!(!s.over, "the browser has ended");
            (s.next, s.used) = (s.next + 1, Some(Instant::now()));
            let mut m = json!({"id": s.next, "method": method, "params": if params.is_null() { json!({}) } else { params }});
            if let Some(of) = session { m["sessionId"] = json!(of) }
            let n = s.next;
            s.waiting.insert(n, tx);
            let _ = self.to.send(Message::text(m.to_string()));
        }
        timeout(ANSWER, rx).await.map_err(|_| anyhow!("the browser did not answer; a dialog may be open in the tab"))?.context("the browser went away")?
    }

    async fn attach(&self, target: String) -> Result<i64> {
        let session = self.ask(None, "Target.attachToTarget", json!({"targetId": target, "flatten": true})).await?["sessionId"].as_str().context("no session")?.to_string();
        let mut s = self.state.lock().unwrap();
        s.last -= 1;
        let id = s.last;
        s.open.push(Open { id, target, session, url: "about:blank".into(), title: String::new() });
        Ok(id)
    }

    fn told(self: &Arc<Self>, mut m: Value, events: &broadcast::Sender<(i64, String, Value)>) {
        let mut s = self.state.lock().unwrap();
        if let Some(n) = m["id"].as_u64() {
            if let Some(tx) = s.waiting.remove(&n) { let _ = tx.send(match m["error"]["message"].as_str() { Some(e) => Err(anyhow!("{e}")), None => Ok(m["result"].take()) }); }
            return;
        }
        let info = m["params"]["targetInfo"].clone();
        let is = |o: &Open, id: &Value| *id == *o.target;
        match m["method"].as_str() {
            Some("Target.targetInfoChanged") => if let Some(o) = s.open.iter_mut().find(|o| is(o, &info["targetId"])) {
                (o.url, o.title) = (info["url"].as_str().unwrap_or_default().into(), info["title"].as_str().unwrap_or_default().into());
            },
            // Opened by a page of ours.
            Some("Target.targetCreated") if info["type"] == "page" && s.open.iter().any(|o| is(o, &info["openerId"])) => {
                let me = self.clone();
                tokio::spawn(async move { let _ = me.attach(info["targetId"].as_str().unwrap_or_default().into()).await; });
            }
            Some("Target.targetDestroyed") => s.open.retain(|o| !is(o, &m["params"]["targetId"])),
            Some(method) => if let Some(o) = s.open.iter().find(|o| m["sessionId"] == *o.session) { let _ = events.send((o.id, method.into(), m["params"].clone())); },
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_usual_browser_starts_and_ends_with_us() {
        let own = Own::new(&[], broadcast::channel(16).0);
        if !own.there() { eprintln!("no browser here; nothing was tested"); return }
        let id = own.open().await.unwrap();
        let v = own.ask("cdp", json!({"tabId": id, "method": "Runtime.evaluate", "params": {"expression": "6 * 7"}})).await.unwrap();
        assert_eq!((id, &v["result"]["value"], own.tabs().len()), (-1, &json!(42), 1));
        own.close().await;
        assert!(own.tabs().is_empty() && own.ask("cdp", json!({"tabId": id})).await.unwrap_err().to_string().contains("has ended"));
        eprintln!("used {:?}", own.command);
    }
}
