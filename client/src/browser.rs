//! Tabs of the user's own browser, through the extension in `extension/`. The user shares a tab with a click; tabs
//! opened from here are shared from the start.
//!
//! A tab with a number below 0 is in a browser of our own (`own.rs`), without the user's logins.
//!
//! A whole action happens here, not one browser command at a time, so it survives a lost connection to the core.
use crate::{own::Own, picture, pb::{Browser as Request, Picture, Seen, Tab, Type, browser::Action}};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
use std::{collections::HashMap, sync::{Arc, Mutex}, time::Duration};
use tokio::{net::{TcpListener, TcpStream}, sync::{broadcast, mpsc, oneshot, watch}, time::{Instant, sleep, timeout}};
use tokio_tungstenite::{accept_hdr_async_with_config, tungstenite::{Message, handshake::server::{ErrorResponse, Request as Hello, Response}, http::StatusCode, protocol::WebSocketConfig}};

pub const PORT: u16 = 18793;
/// Fixed by the key in the manifest. A page could reach this port too, but not with this origin.
const ORIGIN: &str = "chrome-extension://nmbbcebaphkbclnodkgeajjdfaeknkfk";
const ANSWER: Duration = Duration::from_secs(30);
const LOAD: Duration = Duration::from_secs(20);
/// Characters of a page shown at once.
const SHOWN: usize = 20_000;

pub struct Browser { own: Own, extension: Mutex<Option<Extension>>, tabs: Mutex<Vec<Tab>>, trouble: Mutex<String>, events: broadcast::Sender<(i64, String, Value)> }

struct Extension { to: mpsc::UnboundedSender<Message>, next: u64, waiting: HashMap<u64, oneshot::Sender<Result<Value>>> }

impl Browser {
    /// Wait for the extension on `port`, or not at all when it is 0.
    pub fn start(port: u16, own: &[String]) -> Arc<Self> {
        let trouble = if port == 0 { "the browser is turned off in client.yaml" } else { "the Hermod extension is not connected; is the browser running, with the extension?" };
        let events = broadcast::channel(1024).0;
        let me = Arc::new(Browser { own: Own::new(own, events.clone()), extension: Default::default(), tabs: Default::default(), trouble: Mutex::new(trouble.into()), events });
        if port != 0 { tokio::spawn(me.clone().listen(port, trouble)); }
        me
    }

    async fn listen(self: Arc<Self>, port: u16, waiting: &'static str) {
        loop {
            match TcpListener::bind(("127.0.0.1", port)).await {
                Ok(l) => {
                    *self.trouble.lock().unwrap() = waiting.into();
                    while let Ok((tcp, _)) = l.accept().await { tokio::spawn(self.clone().serve(tcp)); }
                }
                Err(e) => {
                    let mut t = self.trouble.lock().unwrap();
                    let now = format!("port {port} for the browser extension is taken: {e}");
                    if *t != now { tracing::warn!("{now}"); *t = now }
                }
            }
            sleep(Duration::from_secs(10)).await;
        }
    }

    async fn serve(self: Arc<Self>, tcp: TcpStream) {
        let known = |r: &Hello, answer: Response| {
            if r.headers().get("origin").is_some_and(|o| o == ORIGIN) { return Ok(answer) }
            let mut no = ErrorResponse::new(None);
            *no.status_mut() = StatusCode::FORBIDDEN;
            Err(no)
        };
        let config = WebSocketConfig::default().max_message_size(Some(64 << 20)).max_frame_size(Some(64 << 20));
        let Ok(Ok(ws)) = timeout(Duration::from_secs(5), accept_hdr_async_with_config(tcp, known, Some(config))).await else { return };
        let (mut sink, mut from) = ws.split();
        let (to, mut outgoing) = mpsc::unbounded_channel();
        // A newer connection takes over; the older one ends as its sender is dropped.
        *self.extension.lock().unwrap() = Some(Extension { to: to.clone(), next: 0, waiting: HashMap::new() });
        self.tabs.lock().unwrap().clear();
        tracing::info!("browser extension connected");
        let mine = to.downgrade();
        drop(to);
        loop {
            tokio::select! {
                m = outgoing.recv() => match m { Some(m) => if sink.send(m).await.is_err() { break }, None => { let _ = sink.close().await; break } },
                m = from.next() => match m {
                    Some(Ok(Message::Text(t))) => if let Ok(v) = serde_json::from_str(&t) { self.told(v) },
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        let mut e = self.extension.lock().unwrap();
        if e.as_ref().is_some_and(|e| mine.upgrade().is_some_and(|m| m.same_channel(&e.to))) {
            *e = None;
            self.tabs.lock().unwrap().clear();
            tracing::info!("browser extension disconnected");
        }
    }

    fn told(&self, mut m: Value) {
        match m["type"].as_str() {
            Some("result") => {
                let waiting = m["id"].as_u64().and_then(|id| self.extension.lock().unwrap().as_mut()?.waiting.remove(&id));
                if let Some(tx) = waiting { let _ = tx.send(match m["error"].as_str() { Some(e) => Err(anyhow!("{}", plain(e))), None => Ok(m["result"].take()) }); }
            }
            Some("tabs") => *self.tabs.lock().unwrap() = m["tabs"].as_array().into_iter().flatten().map(tab).collect(),
            Some("event") => { let _ = self.events.send((m["tabId"].as_i64().unwrap_or(0), m["method"].as_str().unwrap_or_default().into(), m["params"].take())); }
            _ => {}
        }
    }

    async fn ask(&self, op: &str, mut m: Value) -> Result<Value> {
        if m["tabId"].as_i64().is_some_and(|t| t < 0) { return self.own.ask(op, m).await }
        let (tx, rx) = oneshot::channel();
        {
            let mut e = self.extension.lock().unwrap();
            let e = e.as_mut().with_context(|| self.trouble.lock().unwrap().clone())?;
            e.next += 1;
            (m["type"], m["id"], m["op"]) = (json!("request"), json!(e.next), json!(op));
            e.waiting.insert(e.next, tx);
            let _ = e.to.send(Message::text(m.to_string()));
        }
        timeout(ANSWER, rx).await.map_err(|_| anyhow!("the browser did not answer; a dialog may be open in the tab"))?.context("the browser went away")?
    }

    pub async fn close(&self) { self.own.close().await }
    pub fn has_own(&self) -> bool { self.own.there() }
    fn all(&self) -> Vec<Tab> { self.tabs.lock().unwrap().iter().cloned().chain(self.own.tabs()).collect() }

    pub async fn act(self: &Arc<Self>, r: &Request) -> Result<(Seen, Vec<Picture>)> {
        let action = r.action.as_ref().context("this client is too old for that action")?;
        let before: Vec<i64> = self.all().iter().map(|t| t.id).collect();
        let id = match action {
            Action::Tabs(_) => {
                let tabs = self.all();
                let mut notes = vec![];
                if self.extension.lock().unwrap().is_none() { let t = self.trouble.lock().unwrap().clone(); ensure!(!tabs.is_empty(), "{t}"); notes.push(t) }
                return Ok((Seen { tabs, notes, ..Default::default() }, vec![]));
            }
            Action::Close(_) => { self.ask("close", json!({"tabId": r.tab})).await?; return Ok((Seen { notes: vec!["closed".into()], ..Default::default() }, vec![])) }
            // Empty at first: a page that began to load before it was watched may pass for loaded.
            Action::Open(url) if r.own => { address(url)?; self.own.open().await? }
            Action::Open(url) => { address(url)?; tab(&self.ask("open", json!({"url": "about:blank"})).await?).id }
            _ => r.tab,
        };
        let page = Page::watch(self, id, r.accept).await?;
        let mut pictures = vec![];
        let mut seen = match if let Action::Picture(_) = action { page.picture().await.map(|p| { pictures.push(p); Seen::default() }) } else { page.act(action).await } {
            Err(e) if matches!(action, Action::Open(_)) => { let _ = self.ask("close", json!({"tabId": id})).await; return Err(e) }
            r => r?,
        };
        // A browser of our own tells of titles late.
        if id < 0 && let Ok(v) = page.cdp("Runtime.evaluate", json!({"expression": "document.title"})).await && let Some(t) = v["result"]["value"].as_str() { self.own.titled(id, t) }
        page.done().await;
        let tabs = self.all();
        seen.tab = tabs.iter().find(|t| t.id == id).cloned().or(seen.tab);
        seen.tabs = tabs.into_iter().filter(|t| t.id != id && !before.contains(&t.id)).collect();
        seen.notes.extend(page.asked.lock().unwrap().drain(..));
        Ok((seen, pictures))
    }
}

/// Chrome's debugger answers errors as JSON.
fn plain(e: &str) -> String { serde_json::from_str::<Value>(e).ok().and_then(|v| Some(v["message"].as_str()?.to_string())).unwrap_or_else(|| e.into()) }

fn tab(v: &Value) -> Tab {
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    Tab { id: v["tabId"].as_i64().unwrap_or(0), url: s("url"), title: s("title") }
}

/// Web pages only: a file would get around the permission for files.
fn address(url: &str) -> Result<String> {
    let url = url.trim();
    let whole = match url.split_once("://") { Some(_) => url.to_string(), None if url.starts_with("localhost") || url.starts_with("127.") => format!("http://{url}"), None => format!("https://{url}") };
    ensure!(whole.starts_with("http://") || whole.starts_with("https://"), "only http and https pages can be opened");
    Ok(whole)
}

/// One tab during one action.
struct Page { browser: Arc<Browser>, id: i64, frame: String, loading: watch::Receiver<bool>, asked: Arc<Mutex<Vec<String>>>, watcher: tokio::task::JoinHandle<()> }

impl Drop for Page { fn drop(&mut self) { self.watcher.abort() } }

/// Answers when nothing has changed for a while.
const QUIET: &str = "new Promise(done => {
  let timer; const end = () => { watch.disconnect(); done(document.readyState) };
  const watch = new MutationObserver(() => { clearTimeout(timer); timer = setTimeout(end, 300) });
  watch.observe(document, {subtree: true, childList: true, characterData: true});
  timer = setTimeout(end, 300); setTimeout(end, 3000) })";

impl Page {
    async fn watch(browser: &Arc<Browser>, id: i64, accept: bool) -> Result<Page> {
        let mut events = browser.events.subscribe();
        let cdp = |method: &'static str, params: Value| browser.ask("cdp", json!({"tabId": id, "method": method, "params": params}));
        cdp("Page.enable", json!({})).await?;
        cdp("DOM.enable", json!({})).await?;
        // Pages behave as in front, though the user has another one there.
        cdp("Emulation.setFocusEmulationEnabled", json!({"enabled": true})).await?;
        let frame = cdp("Page.getFrameTree", json!({})).await?["frameTree"]["frame"]["id"].as_str().unwrap_or_default().to_string();
        let (tx, loading) = watch::channel(false);
        let asked = Arc::new(Mutex::new(vec![]));
        let watcher = tokio::spawn({
            let (browser, frame, asked) = (browser.clone(), frame.clone(), asked.clone());
            async move {
                loop {
                    let (of, method, p) = match events.recv().await { Ok(e) => e, Err(broadcast::error::RecvError::Lagged(_)) => continue, Err(_) => return };
                    if of != id { continue }
                    match &*method {
                        "Page.frameStartedLoading" if p["frameId"] == *frame => { tx.send_replace(true); }
                        "Page.frameStoppedLoading" if p["frameId"] == *frame => { tx.send_replace(false); }
                        "Page.javascriptDialogOpening" => {
                            let kind = p["type"].as_str().unwrap_or_default();
                            let yes = accept || kind == "alert" || kind == "beforeunload";
                            asked.lock().unwrap().push(format!("the page showed: {}{}", p["message"].as_str().unwrap_or_default(), if kind == "alert" { "" } else if yes { " (answered yes)" } else { " (answered no; use accept to answer yes)" }));
                            let _ = browser.ask("cdp", json!({"tabId": id, "method": "Page.handleJavaScriptDialog", "params": {"accept": yes}})).await;
                        }
                        _ => {}
                    }
                }
            }
        });
        Ok(Page { browser: browser.clone(), id, frame, loading, asked, watcher })
    }

    async fn cdp(&self, method: &str, params: Value) -> Result<Value> { self.browser.ask("cdp", json!({"tabId": self.id, "method": method, "params": params})).await }

    /// Leave the tab to the user as it was.
    async fn done(&self) {
        let _ = self.cdp("Emulation.setFocusEmulationEnabled", json!({"enabled": false})).await;
        let _ = self.cdp("Page.disable", json!({})).await;
    }

    async fn act(&self, action: &Action) -> Result<Seen> {
        let whole = |text: String, offset: usize| {
            let length = text.chars().count();
            Seen { text: text.chars().skip(offset).take(SHOWN).collect(), offset: offset as u32, length: length as u32, ..Default::default() }
        };
        match action {
            Action::Open(url) | Action::Goto(url) => {
                let r = self.cdp("Page.navigate", json!({"url": address(url)?})).await?;
                if let Some(e) = r["errorText"].as_str().filter(|e| !e.is_empty()) { bail!("the page did not open: {e}") }
                self.settle().await;
                return Ok(whole(self.outline().await?, 0));
            }
            Action::Read(offset) => return Ok(whole(self.outline().await?, *offset as usize)),
            Action::Script(s) => {
                let r = self.cdp("Runtime.evaluate", json!({"expression": s, "returnByValue": true, "awaitPromise": true, "replMode": true, "userGesture": true})).await?;
                if let Some(e) = r.get("exceptionDetails") { bail!("{}", e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or("the script failed")) }
                let v = &r["result"];
                return Ok(Seen { value: match &v["value"] { Value::String(s) => s.clone(), Value::Null => v["description"].as_str().or(v["type"].as_str()).unwrap_or("null").into(), v => v.to_string() }, ..Default::default() });
            }
            _ => {}
        }
        let (url, before) = (self.url().await?, self.outline().await?);
        let mut notes = vec![];
        match action {
            Action::Click(n) => notes.extend(self.click(*n).await?),
            Action::Type(t) => self.fill(t).await?,
            Action::Key(k) => self.press(k).await?,
            _ => bail!("not an action in a tab"),
        }
        self.settle().await;
        let after = self.outline().await?;
        let mut seen = if self.url().await? != url || before.is_empty() { whole(after, 0) } else {
            // Where the focus went is not news.
            let (before, after) = (before.replace(" focused", ""), after.replace(" focused", ""));
            let new: String = TextDiff::from_lines(&before, &after).iter_all_changes().filter(|c| c.tag() == ChangeTag::Insert).map(|c| c.value()).collect();
            Seen { changes: true, ..whole(new, 0) }
        };
        seen.notes = notes;
        Ok(seen)
    }

    /// What a user would see of the tab now.
    async fn picture(&self) -> Result<Picture> {
        let r = self.cdp("Page.captureScreenshot", json!({"format": "jpeg", "quality": 80})).await?;
        picture::new(base64::Engine::decode(&base64::prelude::BASE64_STANDARD, r["data"].as_str().unwrap_or_default())?)
    }

    async fn url(&self) -> Result<String> { Ok(self.cdp("Page.getFrameTree", json!({})).await?["frameTree"]["frame"]["url"].as_str().unwrap_or_default().into()) }

    /// Wait until the page has loaded and is quiet, but not for ever: some never are.
    async fn settle(&self) {
        let until = Instant::now() + LOAD;
        let mut loading = self.loading.clone();
        while Instant::now() < until {
            let quiet = timeout(Duration::from_secs(5), self.cdp("Runtime.evaluate", json!({"expression": QUIET, "awaitPromise": true, "returnByValue": true}))).await;
            if matches!(&quiet, Ok(Ok(v)) if v["result"]["value"] == "complete") && !*loading.borrow() { return }
            if *loading.borrow() { let _ = timeout(until - Instant::now(), loading.wait_for(|l| !l)).await; } else { sleep(Duration::from_millis(200)).await }
        }
    }

    async fn outline(&self) -> Result<String> {
        let tree = self.cdp("Page.getFrameTree", json!({})).await?;
        let mut frames = vec![];
        fn collect<'a>(t: &'a Value, all: &mut Vec<&'a Value>) { all.push(&t["frame"]); for c in t["childFrames"].as_array().into_iter().flatten() { collect(c, all) } }
        collect(&tree["frameTree"], &mut frames);
        let mut out = Outline::default();
        for f in frames {
            let nodes = self.cdp("Accessibility.getFullAXTree", json!({"frameId": f["id"]})).await;
            let main = f["id"] == *self.frame;
            match nodes {
                Ok(v) => {
                    let mut part = Outline::default();
                    part.read(v["nodes"].as_array().map_or(&[], |n| n), f["url"].as_str().unwrap_or_default());
                    if main { out = part } else if !part.0.trim().is_empty() { out.line(); out.0 += &format!("--- frame {}\n{}", f["url"].as_str().unwrap_or_default(), part.0) }
                }
                Err(e) if main => return Err(e),
                Err(_) => {} // a frame of another site is out of reach
            }
        }
        out.line();
        Ok(out.0)
    }

    /// Run a function with the element as `this`.
    async fn on(&self, element: i64, function: &str, arguments: Value) -> Result<Value> {
        let gone = |_| anyhow!("element {element} is not on the page any more; read the page again");
        let object = self.cdp("DOM.resolveNode", json!({"backendNodeId": element})).await.map_err(gone)?;
        let r = self.cdp("Runtime.callFunctionOn", json!({"objectId": object["object"]["objectId"], "functionDeclaration": function, "arguments": arguments, "returnByValue": true, "userGesture": true})).await?;
        if let Some(e) = r.get("exceptionDetails") { bail!("{}", e["exception"]["description"].as_str().unwrap_or("the element refused")) }
        Ok(r["result"]["value"].clone())
    }

    async fn click(&self, element: i64) -> Result<Option<String>> {
        // Says no when the element is gone, before anything else can go wrong.
        self.on(element, "function() { this.scrollIntoView?.({block: 'center', behavior: 'instant'}) }", json!([])).await?;
        let quads = self.cdp("DOM.getContentQuads", json!({"backendNodeId": element})).await.unwrap_or_default();
        let Some(q) = quads["quads"][0].as_array().map(|q| q.iter().filter_map(Value::as_f64).collect::<Vec<_>>()).filter(|q| q.len() == 8) else {
            self.on(element, "function() { this.click() }", json!([])).await?;
            return Ok(Some("the element has no place on the page, so it was clicked by script".into()));
        };
        let (x, y) = ((q[0] + q[2] + q[4] + q[6]) / 4.0, (q[1] + q[3] + q[5] + q[7]) / 4.0);
        let cover = self.on(element, "function(x, y) {
            if (this.ownerDocument.defaultView !== top) return null;
            const hit = this.getRootNode().elementFromPoint(x, y), label = this.closest?.('label') ?? this.labels?.[0];
            if (!hit || this.contains(hit) || hit.contains(this) || label?.contains(hit)) return null;
            return '<' + hit.tagName.toLowerCase() + (hit.id ? ' id=' + hit.id : '') + '> ' + (hit.innerText ?? '').trim().slice(0, 80) }", json!([{"value": x}, {"value": y}])).await.unwrap_or_default();
        for (kind, buttons, count) in [("mouseMoved", 0, 0), ("mousePressed", 1, 1), ("mouseReleased", 0, 1)] {
            self.cdp("Input.dispatchMouseEvent", json!({"type": kind, "x": x, "y": y, "button": if count > 0 { "left" } else { "none" }, "buttons": buttons, "clickCount": count})).await?;
        }
        Ok(cover.as_str().map(|c| format!("something lies over the element and got the click: {c}")))
    }

    async fn fill(&self, t: &Type) -> Result<()> {
        let done = self.on(t.element, "function(text) {
            this.scrollIntoView?.({block: 'center', behavior: 'instant'});
            if (this instanceof HTMLSelectElement) {
                const o = [...this.options].find(o => o.label.trim() === text || o.value === text);
                if (!o) throw new Error('there is no such option; there are: ' + [...this.options].map(o => o.label.trim()).join(', '));
                this.value = o.value;
                for (const e of ['input', 'change']) this.dispatchEvent(new Event(e, {bubbles: true}));
                return true;
            }
            // Dates, colours and the like take no typing.
            if (this instanceof HTMLInputElement && ['date', 'time', 'datetime-local', 'month', 'week', 'color', 'range'].includes(this.type)) {
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(this, text);
                for (const e of ['input', 'change']) this.dispatchEvent(new Event(e, {bubbles: true}));
                return true;
            }
            const takesText = this.isContentEditable || this instanceof HTMLTextAreaElement
                || this instanceof HTMLInputElement && !['button', 'submit', 'reset', 'image', 'checkbox', 'radio', 'file'].includes(this.type);
            if (!takesText) throw new Error('nothing can be typed into this element');
            this.focus();
            if (this.select) this.select(); else getSelection().selectAllChildren(this);
            return false }", json!([{"value": t.text}])).await?;
        if done != true {
            if t.text.is_empty() { self.press("Delete").await? } else { self.cdp("Input.insertText", json!({"text": t.text})).await?; }
        }
        if t.submit { self.press("Enter").await? }
        Ok(())
    }

    async fn press(&self, key: &str) -> Result<()> {
        let k = key_event(key)?;
        for kind in [if k["text"].is_null() { "rawKeyDown" } else { "keyDown" }, "keyUp"] {
            let mut e = k.clone();
            e["type"] = json!(kind);
            if kind == "keyUp" { e.as_object_mut().unwrap().remove("text"); }
            self.cdp("Input.dispatchKeyEvent", e).await?;
        }
        Ok(())
    }
}

fn key_event(combination: &str) -> Result<Value> {
    // "+" itself, alone or as in Control++.
    let (held, key) = match combination.strip_suffix('+') {
        Some(rest) if rest.is_empty() || rest.ends_with('+') => (rest.trim_end_matches('+'), "+"),
        _ => combination.rsplit_once('+').unwrap_or(("", combination)),
    };
    let mut modifiers = 0;
    for m in held.split('+').filter(|m| !m.is_empty()) {
        modifiers |= match m { "Alt" => 1, "Control" | "Ctrl" => 2, "Meta" | "Command" => 4, "Shift" => 8, _ => bail!("there is no key {m} to hold") };
    }
    let named = [("Enter", 13), ("Tab", 9), ("Escape", 27), ("Backspace", 8), ("Delete", 46), ("Space", 32), ("ArrowLeft", 37), ("ArrowUp", 38), ("ArrowRight", 39), ("ArrowDown", 40), ("PageUp", 33), ("PageDown", 34), ("End", 35), ("Home", 36)];
    let (name, code, number, text) = match named.iter().find(|(n, _)| *n == key) {
        Some(("Space", n)) => (" ".into(), "Space".into(), *n, Some(" ".to_string())),
        Some((name, n)) => (name.to_string(), name.to_string(), *n, (*name == "Enter").then(|| "\r".into())),
        None => {
            let c = key.chars().next().filter(|_| key.chars().count() == 1).with_context(|| format!("there is no key {key}; use names such as Enter, ArrowDown or a"))?;
            let upper = c.to_ascii_uppercase();
            let code = if upper.is_ascii_uppercase() { format!("Key{upper}") } else if c.is_ascii_digit() { format!("Digit{c}") } else { String::new() };
            (c.to_string(), code, if c.is_ascii_alphanumeric() { upper as i32 } else { 0 }, Some(c.to_string()))
        }
    };
    let mut e = json!({"key": name, "code": code, "windowsVirtualKeyCode": number, "modifiers": modifiers});
    // With Control or the like held, a key is a command and writes nothing.
    if let Some(t) = text.filter(|_| modifiers & 7 == 0) { e["text"] = json!(t) }
    if modifiers == 2 && key.eq_ignore_ascii_case("a") { e["commands"] = json!(["selectAll"]) }
    Ok(e)
}

/// A page as text: what a reader would see, with a number at everything that can be used.
#[derive(Default)]
struct Outline(String);

impl Outline {
    fn line(&mut self) { while self.0.ends_with(' ') { self.0.pop(); } if !self.0.is_empty() && !self.0.ends_with('\n') { self.0.push('\n') } }
    fn word(&mut self, s: &str) { if !self.0.is_empty() && !self.0.ends_with(['\n', ' ']) { self.0.push(' ') } self.0 += s }

    fn read(&mut self, nodes: &[Value], base: &str) {
        let by_id: HashMap<&str, &Value> = nodes.iter().filter_map(|n| Some((n["nodeId"].as_str()?, n))).collect();
        if let Some(root) = nodes.iter().find(|n| n.get("parentId").is_none()) { self.node(root, &by_id, base, 0) }
    }

    fn node(&mut self, n: &Value, all: &HashMap<&str, &Value>, base: &str, depth: usize) {
        if depth > 500 { return }
        let children = |me: &mut Self| for c in n["childIds"].as_array().into_iter().flatten() { if let Some(c) = c.as_str().and_then(|c| all.get(c)) { me.node(c, all, base, depth + 1) } };
        if n["ignored"] == true { return children(self) }
        let role = n["role"]["value"].as_str().unwrap_or_default();
        let name = one_line(n["name"]["value"].as_str().unwrap_or_default());
        let property = |k: &str| n["properties"].as_array().into_iter().flatten().find(|p| p["name"] == k).map(|p| &p["value"]["value"]);
        match role {
            "InlineTextBox" => {}
            "StaticText" => self.word(&name),
            "LineBreak" => self.line(),
            "button" | "link" | "textbox" | "searchbox" | "checkbox" | "radio" | "combobox" | "listbox" | "switch" | "tab" | "menuitem" | "menuitemcheckbox" | "menuitemradio" | "option" | "slider" | "spinbutton" | "treeitem" | "Date" | "DateTime" | "InputTime" | "ColorWell" | "DisclosureTriangle" => {
                let mut s = format!("[{} {role} \"{}\"", n["backendDOMNodeId"], name.chars().take(200).collect::<String>());
                if let Some(v) = n["value"]["value"].as_str().filter(|v| !v.is_empty() && *v != name) { s += &format!(" = \"{}\"", one_line(v).chars().take(200).collect::<String>()) }
                for p in ["checked", "selected", "expanded", "pressed", "disabled", "focused"] {
                    match property(p) { Some(Value::Bool(true)) => s += &format!(" {p}"), Some(Value::String(v)) if v == "true" || v == "mixed" => s += &format!(" {p}"), Some(Value::Bool(false)) if p == "expanded" => s += " collapsed", _ => {} }
                }
                if let Some(u) = property("url").and_then(Value::as_str) { s += &format!(" -> {}", short(u, base)) }
                s.push(']');
                if role != "link" && role != "button" { self.line() }
                self.word(&s);
                if matches!(role, "combobox" | "listbox" | "treeitem") || name.is_empty() { children(self) }
            }
            "heading" => { self.line(); self.0 += &format!("{} ", "#".repeat(property("level").and_then(Value::as_u64).unwrap_or(2).clamp(1, 6) as usize)); children(self); self.line() }
            "image" | "img" => if !name.is_empty() { self.word(&format!("(image: {})", name.chars().take(200).collect::<String>())) },
            "listitem" => { self.line(); self.0 += "- "; children(self); self.line() }
            "ListMarker" => {}
            "cell" | "gridcell" | "columnheader" | "rowheader" => { self.word("|"); children(self) }
            "strong" | "emphasis" | "code" | "mark" | "time" | "superscript" | "subscript" | "LabelText" | "abbr" | "insertion" | "deletion" => children(self),
            _ => { self.line(); children(self); self.line() }
        }
    }
}

fn one_line(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ") }

/// Without the site when it is the page's own.
fn short(url: &str, base: &str) -> String {
    let site = base.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
    let s = url.strip_prefix(&site).filter(|r| site.len() > 8 && r.starts_with('/')).unwrap_or(url);
    if s.chars().count() > 120 { s.chars().take(120).chain(['…']).collect() } else { s.into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb::Empty;
    use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};

    async fn connect(port: u16, origin: &str) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>> {
        for _ in 0..50 { if TcpStream::connect(("127.0.0.1", port)).await.is_ok() { break } sleep(Duration::from_millis(20)).await }
        let mut r = format!("ws://127.0.0.1:{port}/").into_client_request()?;
        r.headers_mut().insert("origin", origin.parse()?);
        Ok(connect_async(r).await?.0)
    }
    fn free() -> u16 { std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port() }
    fn tabs() -> Request { Request { action: Some(Action::Tabs(Empty {})), ..Default::default() } }

    #[tokio::test]
    async fn only_the_extension_may_connect_and_its_tabs_go_with_it() {
        let port = free();
        let b = Browser::start(port, &[]);
        assert!(connect(port, "https://example.com").await.is_err());
        assert!(b.act(&tabs()).await.unwrap_err().to_string().contains("not connected"));
        let mut ws = connect(port, ORIGIN).await.unwrap();
        ws.send(Message::text(r#"{"type":"tabs","tabs":[{"tabId":7,"url":"u","title":"t"}]}"#)).await.unwrap();
        while b.tabs.lock().unwrap().is_empty() { sleep(Duration::from_millis(5)).await }
        assert_eq!(b.act(&tabs()).await.unwrap().0.tabs, [Tab { id: 7, url: "u".into(), title: "t".into() }]);
        let close = tokio::spawn({ let b = b.clone(); async move { b.act(&Request { tab: 9, action: Some(Action::Close(Empty {})), ..Default::default() }).await } });
        let m: Value = serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!((&m["op"], &m["tabId"]), (&json!("close"), &json!(9)));
        ws.send(Message::text(json!({"type": "result", "id": m["id"], "error": "Tab 9 is not shared"}).to_string())).await.unwrap();
        assert!(close.await.unwrap().unwrap_err().to_string().contains("not shared"));
        let waiting = tokio::spawn({ let b = b.clone(); async move { b.act(&Request { tab: 7, action: Some(Action::Read(0)), ..Default::default() }).await } });
        ws.next().await.unwrap().unwrap();
        drop(ws);
        assert!(waiting.await.unwrap().unwrap_err().to_string().contains("went away"));
        assert!(b.act(&tabs()).await.is_err());
    }

    #[test]
    fn keys_and_addresses() {
        let k = |s: &str| key_event(s).unwrap();
        assert_eq!(k("Enter")["text"], "\r");
        assert_eq!((&k("a")["text"], &k("a")["code"]), (&json!("a"), &json!("KeyA")));
        assert_eq!((k("Control+Shift+k").get("text"), &k("Control+Shift+k")["modifiers"]), (None, &json!(10)));
        assert_eq!((&k("+")["key"], &k("Control++")["key"], &k("Control++")["modifiers"]), (&json!("+"), &json!("+"), &json!(2)));
        assert!(key_event("Hyper+a").is_err() && key_event("enter").is_err());
        assert_eq!(address("example.com/a").unwrap(), "https://example.com/a");
        assert_eq!(address("localhost:3000").unwrap(), "http://localhost:3000");
        assert!(address("file:///etc/passwd").is_err() && address("chrome://settings").is_err());
        assert_eq!((short("https://a.b/c", "https://a.b/x"), short("https://a.bc/", "https://a.b/x")), ("/c".into(), "https://a.bc/".into()));
    }
}
