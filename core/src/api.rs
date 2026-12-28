//! The API for user interfaces. API.md describes it.
use crate::{config::{EFFORTS, Provider}, engine::{Engine, Event, Job}, nodes::pb::{Attach, Picture, Empty, Listen, RecordInput, Size, heard::Heard, record_input::Input as Said, TerminalInput, terminal_input::Input, terminal_output::Output}, store::{Item, Kind, Session, State}};
use axum::{Json, Router, extract::{WebSocketUpgrade, ws::{Message as Frame, WebSocket}, FromRequest, FromRequestParts, Path, State as Shared, rejection::{JsonRejection, QueryRejection}},
    http::{HeaderMap, StatusCode}, response::{IntoResponse, Response, sse::{self, KeepAlive, Sse}}, routing::{get, post}};
use futures_util::{Stream, StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{convert::Infallible, sync::Arc, time::{Duration, Instant}};
use tokio::sync::broadcast;

struct Problem(StatusCode, String);
type Reply<T = Json<Value>> = Result<T, Problem>;

impl IntoResponse for Problem {
    fn into_response(self) -> Response { (self.0, Json(json!({"error": self.1}))).into_response() }
}
impl From<anyhow::Error> for Problem {
    fn from(e: anyhow::Error) -> Self { tracing::error!("{e:#}"); Problem(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")) }
}
impl From<JsonRejection> for Problem { fn from(e: JsonRejection) -> Self { Problem(e.status(), e.body_text()) } }
impl From<QueryRejection> for Problem { fn from(e: QueryRejection) -> Self { Problem(e.status(), e.body_text()) } }
fn wrong(message: impl ToString) -> Problem { Problem(StatusCode::BAD_REQUEST, message.to_string()) }
fn missing(what: &str) -> Problem { Problem(StatusCode::NOT_FOUND, format!("no such {what}")) }

/// Json and Query whose errors look like all others.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(Problem))]
struct Body<T>(T);
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(Problem))]
struct Query<T>(T);

type Core = Shared<Arc<Engine>>;

pub fn routes(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/profiles", get(profiles))
        .route("/api/models", get(models))
        .route("/api/limits", get(limits))
        .route("/api/usage", get(usage))
        .route("/api/nodes", get(nodes).post(add_node))
        .route("/api/nodes/{name}", axum::routing::delete(remove_node))
        .route("/api/nodes/{name}/terminals/{id}", get(terminal))
        .route("/api/nodes/{name}/recordings/{id}", get(record))
        .route("/api/sessions", get(list).post(create))
        .route("/api/sessions/{id}", get(show).patch(change).delete(delete))
        .route("/api/sessions/{id}/items", get(items))
        .route("/api/sessions/{id}/messages", post(say))
        .route("/api/sessions/{id}/pictures", post(add_picture).layer(axum::extract::DefaultBodyLimit::max(PICTURE)))
        .route("/api/sessions/{id}/fork", post(fork))
        .route("/api/sessions/{id}/ask", post(ask))
        .route("/api/sessions/{id}/context", get(context))
        .route("/api/sessions/{id}/stop", post(stop))
        .route("/api/sessions/{id}/resume", post(resume))
        .route("/api/sessions/{id}/events", get(events))
        .route("/api/sessions/{id}/jobs", get(jobs))
        .route("/api/jobs/{id}", get(job))
        .route("/api/jobs/{id}/stop", post(stop_job))
        .route("/api/sessions/{id}/goal", axum::routing::put(set_goal).delete(drop_goal))
        .route("/api/sessions/{id}/agents", get(agents))
        .route("/api/calls/{id}/answer", post(answer))
        .route("/api/schedules", get(schedules).post(add_schedule))
        .route("/api/schedules/{id}", axum::routing::delete(remove_schedule))
        .route("/api/schedules/{id}/run", post(run_schedule))
        .route("/api/audit", get(audit))
        .route("/api/events", get(all_events))
        .route("/api/pictures/{id}", get(picture))
        .route("/api/search", get(search))
        .fallback(async || missing("endpoint"))
        .with_state(engine)
}

async fn status(Shared(e): Core) -> Json<Value> { Json(json!({"version": env!("CARGO_PKG_VERSION"), "nodes": e.nodes.connected()})) }

async fn profiles(Shared(e): Core) -> Json<Value> {
    Json(e.config.profiles.iter().map(|(name, p)| json!({"name": name, "node": p.node, "model": p.model.as_ref().unwrap_or(&e.config.defaults.model)})).collect())
}

/// Every provider answers for itself; one that does not is named with its problem.
async fn models(Shared(e): Core) -> Json<Value> {
    let all = e.config.providers.iter().map(async |(name, p)| match crate::provider::models(&e.http, p).await {
        Ok(m) => json!({"provider": name, "models": m}),
        Err(problem) => json!({"provider": name, "models": [], "problem": format!("{problem:#}")}),
    });
    Json(futures_util::future::join_all(all).await.into())
}

async fn limits(Shared(e): Core) -> Json<Value> {
    Json(e.config.providers.iter().filter_map(|(name, p)| {
        let seen = match p { Provider::ClaudeCode { seen, .. } => seen, Provider::Codex(c) => &c.seen, Provider::Openai { .. } => return None };
        let l = seen.lock().unwrap().clone()?;
        Some(json!({"provider": name, "at": l.at, "windows": l.windows}))
    }).collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Days { days: Option<u32> }

async fn usage(Shared(e): Core, Query(q): Query<Days>) -> Reply { Ok(Json(e.store.usage(crate::when::now() - f64::from(q.days.unwrap_or(30).min(366)) * 86_400.0).await?.into())) }

async fn nodes(Shared(e): Core) -> Reply {
    Ok(Json(e.store.peers("node").await?.into_iter().map(|(name, f)| match e.nodes.about(&name) {
        Some(m) => json!({"name": name, "fingerprint": f, "connected": true, "os": m.os, "version": m.version, "allow": m.allow}),
        None => json!({"name": name, "fingerprint": f, "connected": false}),
    }).collect()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewNode { name: String, fingerprint: String }

async fn add_node(Shared(e): Core, Body(n): Body<NewNode>) -> Reply<StatusCode> {
    if n.name.is_empty() || n.name.len() > 64 || !n.name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) { return Err(wrong("a node name is letters, digits, - _ and .")) }
    let f = crate::checked_fingerprint(&n.fingerprint).map_err(wrong)?;
    // Not a way for one UI to take over the key of another.
    if e.store.peer(&f).is_some_and(|(role, _)| role != "node") { return Err(Problem(StatusCode::CONFLICT, "that key belongs to a UI".into())) }
    if e.store.peers("node").await?.iter().any(|(name, g)| *name == n.name && *g != f) { return Err(Problem(StatusCode::CONFLICT, "there is a node with that name; remove it first".into())) }
    e.store.trust("node", &n.name, &f).await?;
    Ok(StatusCode::CREATED)
}

async fn remove_node(Shared(e): Core, Path(name): Path<String>) -> Reply<StatusCode> {
    if !e.store.distrust("node", &name).await? { return Err(missing("node")) }
    e.nodes.detach(&name);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Terminal { #[serde(default)] cwd: String, #[serde(default)] columns: u32, #[serde(default)] rows: u32 }

/// What a UI says in a text frame; keys come in binary frames.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Control { Size { columns: u32, rows: u32 }, Close { #[allow(dead_code)] close: bool } }

async fn terminal(Shared(e): Core, Path((name, id)): Path<(String, String)>, Query(q): Query<Terminal>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(async move |mut ws| {
        if let Err(problem) = attached(&e, &name, Attach { id, cwd: q.cwd, size: Some(Size { columns: q.columns, rows: q.rows }) }, &mut ws).await {
            let _ = ws.send(Frame::Text(json!({"error": format!("{problem:#}")}).to_string().into())).await;
        }
    })
}

async fn attached(e: &Engine, node: &str, attach: Attach, ws: &mut WebSocket) -> anyhow::Result<()> {
    let (to, input) = tokio::sync::mpsc::channel(64);
    let say = async |i| to.send(TerminalInput { input: Some(i) }).await;
    e.store.audit_ui(&attach.id, node, "open terminal", json!({"cwd": attach.cwd}).to_string()).await?;
    say(Input::Attach(attach)).await?;
    let mut shown = e.nodes.terminal(node, input).await?;
    loop {
        tokio::select! {
            o = shown.message() => match o.map_err(|s| anyhow::anyhow!("{}", s.message()))?.and_then(|o| o.output) {
                Some(Output::Screen(b)) => ws.send(Frame::Binary(b.into())).await?,
                Some(Output::Ended(code)) => { ws.send(Frame::Text(json!({"ended": code}).to_string().into())).await?; return Ok(()) }
                None => anyhow::bail!("the node went away"),
            },
            f = ws.recv() => match f {
                Some(Ok(Frame::Binary(k))) => say(Input::Keys(k.into())).await?,
                Some(Ok(Frame::Text(t))) => say(match serde_json::from_str(&t)? { Control::Size { columns, rows } => Input::Size(Size { columns, rows }), Control::Close { .. } => Input::Close(Empty {}) }).await?,
                Some(Ok(Frame::Close(_)) | Err(_)) | None => return Ok(()),
                Some(Ok(_)) => {}
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record { #[serde(default = "microphone")] sources: String, #[serde(default)] have: u64 }
fn microphone() -> String { "microphone".into() }

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RecordControl { Have { have: u64 }, Stop { #[allow(dead_code)] stop: bool } }

async fn record(Shared(e): Core, Path((name, id)): Path<(String, String)>, Query(q): Query<Record>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(async move |mut ws| {
        let mut l = Listen { id, have: q.have, ..Default::default() };
        for s in q.sources.split(',') { match s { "microphone" => l.microphone = true, "output" => l.output = true, _ => {} } }
        if let Err(problem) = recorded(&e, &name, l, &mut ws).await { let _ = ws.send(Frame::Text(json!({"error": format!("{problem:#}")}).to_string().into())).await; }
    })
}

/// A UI that is silent for so long is gone, even if its connection does not say so. The microphone must not stay open for it.
const GONE: Duration = Duration::from_secs(45);

async fn recorded(e: &Engine, node: &str, l: Listen, ws: &mut WebSocket) -> anyhow::Result<()> {
    let (to, input) = tokio::sync::mpsc::channel(64);
    let say = async |i| to.send(RecordInput { input: Some(i) }).await;
    e.store.audit_ui(&l.id, node, "record", json!({"microphone": l.microphone, "output": l.output}).to_string()).await?;
    say(Said::Listen(l)).await?;
    let mut heard = e.nodes.record(node, input).await?;
    let (mut last, mut ping) = (Instant::now(), tokio::time::interval(GONE / 3));
    loop {
        tokio::select! {
            h = heard.message() => match h.map_err(|s| anyhow::anyhow!("{}", s.message()))?.and_then(|h| h.heard) {
                Some(Heard::Utterance(u)) => {
                    let about = json!({"utterance": u.number, "source": if u.output { "output" } else { "microphone" }, "audio": u.audio.len(), "played": u.played.len()});
                    ws.send(Frame::Text(about.to_string().into())).await?;
                    ws.send(Frame::Binary([u.audio, u.played].concat().into())).await?;
                }
                Some(Heard::Recording(r)) => ws.send(Frame::Text(json!({"recording": r.running, "talking": r.talking, "problem": r.problem}).to_string().into())).await?,
                None if e.nodes.about(node).is_none() => anyhow::bail!("the node went away"),
                None => { ws.send(Frame::Close(None)).await?; return Ok(()) }
            },
            _ = ping.tick() => {
                if last.elapsed() > GONE { return Ok(()) }
                ws.send(Frame::Ping(Default::default())).await?;
            }
            f = ws.recv() => {
                last = Instant::now();
                match f {
                    Some(Ok(Frame::Text(t))) => say(match serde_json::from_str(&t)? { RecordControl::Have { have } => Said::Have(have), RecordControl::Stop { .. } => Said::Stop(Empty {}) }).await?,
                    Some(Ok(Frame::Close(_)) | Err(_)) | None => return Ok(()),
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

fn default_profile() -> String { "default".into() }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List { #[serde(default = "default_profile")] profile: String, before: Option<f64>, limit: Option<u32> }

async fn list(Shared(e): Core, Query(q): Query<List>) -> Reply<Json<Vec<Session>>> {
    Ok(Json(e.store.sessions(&q.profile, q.before.unwrap_or(f64::MAX), q.limit.unwrap_or(50).min(500)).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New { #[serde(default = "default_profile")] profile: String, title: Option<String>, model: Option<String>, node: Option<String>, effort: Option<String>, #[serde(default)] workdir: String, #[serde(default = "yes")] digest: bool }
fn yes() -> bool { true }

/// "" for the model's own way.
fn check_effort(e: &Option<String>) -> Reply<()> {
    match e { Some(e) if !e.is_empty() && !EFFORTS.contains(&&**e) => Err(wrong(format!("effort is one of {}", EFFORTS.join(", ")))), _ => Ok(()) }
}

async fn create(Shared(e): Core, Body(n): Body<New>) -> Reply<(StatusCode, Json<Session>)> {
    let p = e.config.profiles.get(&n.profile).ok_or_else(|| wrong("no such profile"))?;
    let model = n.model.or_else(|| p.model.clone()).unwrap_or_else(|| e.config.defaults.model.clone());
    e.config.provider(&model).map_err(wrong)?;
    check_effort(&n.effort)?;
    let effort = n.effort.or_else(|| p.effort.clone()).or_else(|| e.config.defaults.effort.clone()).filter(|e| !e.is_empty());
    let id = uuid::Uuid::new_v4().to_string();
    let mut s = Session { id: id.clone(), node: n.node.unwrap_or_else(|| p.node.clone()), profile_id: n.profile, title: n.title, model, effort, workdir: n.workdir, digest: n.digest, ..Default::default() };
    s.system = e.system(&s);
    e.store.create(s, None).await?;
    e.send(&id, Event::State { state: State::Idle });
    Ok((StatusCode::CREATED, Json(find(&e, &id).await?)))
}

async fn find(e: &Engine, id: &str) -> Reply<Session> { e.store.session(id).await?.ok_or_else(|| missing("chat")) }

async fn show(Shared(e): Core, Path(id): Path<String>) -> Reply<Json<Session>> { Ok(Json(find(&e, &id).await?)) }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change { title: Option<String>, model: Option<String>, node: Option<String>, effort: Option<String> }

/// A new model or node counts from the next model call.
async fn change(Shared(e): Core, Path(id): Path<String>, Body(c): Body<Change>) -> Reply<Json<Session>> {
    if let Some(m) = &c.model { e.config.provider(m).map_err(wrong)?; }
    check_effort(&c.effort)?;
    let title = c.title.clone();
    if !e.store.change(&id, c.title, c.model, c.node, c.effort).await? { return Err(missing("chat")) }
    if let Some(title) = title { e.send(&id, Event::Title { title }) }
    Ok(Json(find(&e, &id).await?))
}

async fn delete(Shared(e): Core, Path(id): Path<String>) -> Reply<StatusCode> {
    if !e.delete(&id).await? { find(&e, &id).await?; return Err(Problem(StatusCode::CONFLICT, "the chat is at work; stop it first".into())) }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct After { #[serde(default)] after: i64 }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Part { #[serde(default)] after: i64, before: Option<i64>, limit: Option<u32> }

async fn items(Shared(e): Core, Path(id): Path<String>, Query(q): Query<Part>) -> Reply {
    find(&e, &id).await?;
    Ok(Json(json!(e.store.some_items(&id, q.after, q.before.unwrap_or(i64::MAX), q.limit.unwrap_or(u32::MAX)).await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message { #[serde(default)] text: String, #[serde(default)] pictures: Vec<String>, key: Option<String> }

async fn say(Shared(e): Core, Path(id): Path<String>, Body(m): Body<Message>) -> Reply<StatusCode> {
    find(&e, &id).await?;
    if m.text.trim().is_empty() && m.pictures.is_empty() { return Err(wrong("the message is empty")) }
    if e.store.own_pictures(&id, m.pictures.clone()).await? != m.pictures.len() { return Err(wrong("no such picture in this chat")) }
    e.post(&id, Item::User { text: m.text, pictures: m.pictures }, m.key).await?;
    Ok(StatusCode::ACCEPTED)
}

/// Models take less than this.
const PICTURE: usize = 10 << 20;

/// The body is the picture. What it is, it says itself.
async fn add_picture(Shared(e): Core, Path(id): Path<String>, data: axum::body::Bytes) -> Reply<(StatusCode, Json<Value>)> {
    find(&e, &id).await?;
    let kind = match &data[..] { [0x89, b'P', b'N', b'G', ..] => "png", [0xff, 0xd8, 0xff, ..] => "jpeg", [b'G', b'I', b'F', b'8', ..] => "gif", [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "webp", _ => return Err(wrong("not a PNG, JPEG, GIF or WebP picture")) };
    let id = e.store.add_picture(&id, Picture { r#type: format!("image/{kind}"), data: data.into() }).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": id}))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fork { item: i64, title: Option<String> }

async fn fork(Shared(e): Core, Path(id): Path<String>, Body(f): Body<Fork>) -> Reply<(StatusCode, Json<Session>)> {
    let of = find(&e, &id).await?;
    let new = uuid::Uuid::new_v4().to_string();
    let title = f.title.filter(|t| !t.trim().is_empty()).or_else(|| of.title.clone());
    // The same system prompt and tools, so that the provider still knows the beginning.
    let s = Session { id: new.clone(), title, kind: Kind::Chat, parent: None, depth: 0, schedule_id: None, goal: None, todo: None, ..of };
    if !e.store.fork(&id, f.item, s).await? { return Err(wrong("a chat can only be forked at a finished reply")) }
    e.send(&new, Event::State { state: State::Idle });
    Ok((StatusCode::CREATED, Json(find(&e, &new).await?)))
}

async fn ask(Shared(e): Core, Path(id): Path<String>, Body(q): Body<Text>) -> Reply {
    let s = find(&e, &id).await?;
    if q.text.trim().is_empty() { return Err(wrong("the question is empty")) }
    Ok(Json(json!({"text": e.aside(&s, &q.text).await.map_err(|e| Problem(StatusCode::BAD_GATEWAY, format!("{e:#}")))?})))
}

async fn context(Shared(e): Core, Path(id): Path<String>) -> Reply { let (used, size) = e.fill(&find(&e, &id).await?).await?; Ok(Json(json!({"used": used, "size": size}))) }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text { text: String }

async fn set_goal(Shared(e): Core, Path(id): Path<String>, Body(g): Body<Text>) -> Reply<Json<Session>> {
    find(&e, &id).await?;
    if g.text.trim().is_empty() { return Err(wrong("the goal is empty")) }
    e.set_goal(&id, Some(g.text)).await?;
    Ok(Json(find(&e, &id).await?))
}
async fn drop_goal(Shared(e): Core, Path(id): Path<String>) -> Reply<StatusCode> { find(&e, &id).await?; e.set_goal(&id, None).await?; Ok(StatusCode::NO_CONTENT) }

async fn agents(Shared(e): Core, Path(id): Path<String>) -> Reply<Json<Vec<Session>>> { find(&e, &id).await?; Ok(Json(e.store.children(&id).await?)) }

async fn answer(Shared(e): Core, Path(id): Path<String>, Body(a): Body<Text>) -> Reply<StatusCode> {
    if !e.store.answer(&id, a.text).await? { return Err(missing("open question")) }
    e.answered.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Of { profile: Option<String> }

async fn schedules(Shared(e): Core, Query(q): Query<Of>) -> Reply { Ok(Json(json!(e.store.schedules(q.profile.as_deref()).await?))) }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSchedule { #[serde(default = "default_profile")] profile: String, title: Option<String>, plan: String, task: String, #[serde(default)] command: bool, node: Option<String>, model: Option<String>, #[serde(default)] workdir: String }

async fn add_schedule(Shared(e): Core, Body(n): Body<NewSchedule>) -> Reply<(StatusCode, Json<Value>)> {
    if !e.config.profiles.contains_key(&n.profile) { return Err(wrong("no such profile")) }
    if n.task.trim().is_empty() { return Err(wrong("the task is empty")) }
    let one = e.new_schedule(&uuid::Uuid::new_v4().to_string(), &n.profile, n.title, &n.plan, n.task, n.command, n.node, n.model, n.workdir).map_err(|e| wrong(format!("{e:#}")))?;
    let shown = json!(one);
    e.store.add_schedule(one).await?;
    e.due.notify_one();
    Ok((StatusCode::CREATED, Json(shown)))
}
async fn remove_schedule(Shared(e): Core, Path(id): Path<String>) -> Reply<StatusCode> { if e.store.remove_schedule(&id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(missing("schedule")) } }

/// Now, besides its times.
async fn run_schedule(Shared(e): Core, Path(id): Path<String>) -> Reply {
    let one = e.store.schedules(None).await?.into_iter().find(|s| s.id == id).ok_or_else(|| missing("schedule"))?;
    let next = one.next;
    let started = e.fire(one, next, crate::when::now()).await?.ok_or_else(|| Problem(StatusCode::CONFLICT, "the run before has not ended".into()))?;
    Ok(Json(json!({"session_id": started})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Audit { node: Option<String>, before: Option<i64>, limit: Option<u32> }

async fn audit(Shared(e): Core, Query(q): Query<Audit>) -> Reply { Ok(Json(json!(e.store.audit(q.node, q.before.unwrap_or(i64::MAX), q.limit.unwrap_or(100).min(1000)).await?))) }

fn about(id: &str, j: &Job) -> Value { json!({"call_id": id, "session_id": j.chat, "node": j.node, "command": j.command, "created": j.since}) }

async fn jobs(Shared(e): Core, Path(id): Path<String>) -> Reply { find(&e, &id).await?; Ok(Json(e.jobs(Some(&id)).iter().map(|(id, j)| about(id, j)).collect())) }

async fn job(Shared(e): Core, Path(id): Path<String>) -> Reply {
    let (id, j) = e.jobs(None).into_iter().find(|j| j.0 == id).ok_or_else(|| missing("running command"))?;
    let mut v = about(&id, &j);
    v["output"] = json!(j.output());
    Ok(Json(v))
}

async fn stop_job(Shared(e): Core, Path(id): Path<String>) -> Reply { if e.stop_job(&id) { Ok(Json(json!({"stopping": true}))) } else { Err(missing("running command")) } }

/// A picture never changes, so it may be kept.
async fn picture(Shared(e): Core, Path(id): Path<String>) -> Reply<Response> {
    let p = e.store.pictures(vec![id]).await?.into_values().next().ok_or_else(|| missing("picture"))?;
    Ok(([("content-type", p.r#type), ("cache-control", "private, max-age=31536000, immutable".into())], p.data).into_response())
}

async fn stop(Shared(e): Core, Path(id): Path<String>) -> Reply { find(&e, &id).await?; Ok(Json(json!({"stopping": e.stop(&id).await?}))) }
async fn resume(Shared(e): Core, Path(id): Path<String>) -> Reply { find(&e, &id).await?; Ok(Json(json!({"resumed": e.go_on(&id).await?}))) }

fn frame(id: Option<i64>, kind: &str, data: &impl serde::Serialize) -> Result<sse::Event, Infallible> {
    let e = sse::Event::default().event(kind).json_data(data).expect("plain data");
    Ok(match id { Some(n) => e.id(n.to_string()), None => e })
}

/// The kind of an event, and the rest of it.
fn live(e: &Event) -> Result<sse::Event, Infallible> {
    let mut data = serde_json::to_value(e).expect("plain data");
    let kind = data.as_object_mut().and_then(|o| o.remove("event"));
    frame(if let Event::Item { id, .. } = e { Some(*id) } else { None }, kind.as_ref().and_then(Value::as_str).unwrap_or("?"), &data)
}

type Events = Sse<sse::KeepAliveStream<std::pin::Pin<Box<dyn Stream<Item = Result<sse::Event, Infallible>> + Send>>>>;
fn send(s: impl Stream<Item = Result<sse::Event, Infallible>> + Send + 'static) -> Events { Sse::new(Box::pin(s) as _).keep_alive(KeepAlive::default()) }

/// A reader too slow for the live events is cut off, and catches up by connecting again.
fn receive(rx: broadcast::Receiver<(Arc<str>, Event)>) -> impl Stream<Item = (Arc<str>, Event)> { stream::unfold(rx, async |mut rx| Some((rx.recv().await.ok()?, rx))) }

async fn events(Shared(e): Core, Path(id): Path<String>, Query(q): Query<After>, headers: HeaderMap) -> Reply<Events> {
    let after = headers.get("last-event-id").and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(q.after);
    // Watching starts before the history is read, so nothing falls between them. An item can come in both.
    let (now, rx) = e.watch(&id);
    let s = find(&e, &id).await?;
    let mut first: Vec<_> = e.store.items(&id, after).await?.iter().map(|i| frame(Some(i.id), "item", i)).collect();
    let mut data = json!(now);
    data["state"] = json!(s.state);
    data["waiting"] = json!(e.store.waiting(&id).await?);
    first.push(frame(None, "now", &data));
    let rest = receive(rx).filter_map(move |(of, event)| std::future::ready((*of == *id).then(|| live(&event))));
    Ok(send(stream::iter(first).chain(rest)))
}

/// States and titles of all chats, for a list of them.
async fn all_events(Shared(e): Core) -> Events {
    send(receive(e.watch("").1).filter_map(|(id, event)| std::future::ready(matches!(event, Event::State { .. } | Event::Title { .. } | Event::Asking { .. } | Event::Deleted).then(|| {
        let mut data = serde_json::to_value(&event).expect("plain data");
        let kind = data.as_object_mut().and_then(|o| o.remove("event"));
        data["session_id"] = json!(*id);
        frame(None, kind.as_ref().and_then(Value::as_str).unwrap_or("?"), &data)
    }))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find { q: String, #[serde(default = "default_profile")] profile: String, session: Option<String>, limit: Option<u32> }

async fn search(Shared(e): Core, Query(q): Query<Find>) -> Reply { Ok(Json(json!(e.store.search(&q.profile, q.session.as_deref(), &q.q, q.limit.unwrap_or(50).min(500)).await?))) }
