//! Everything that must survive a crash. The next thing a chat has to do is always derived from here.
use crate::nodes::pb::Picture;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, path::Path, sync::{Arc, Mutex}};

#[derive(Clone)]
pub struct Store(Arc<Mutex<Connection>>);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions(
  id TEXT PRIMARY KEY, profile_id TEXT NOT NULL, title TEXT, model TEXT NOT NULL, effort TEXT, node TEXT NOT NULL, system TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'idle',
  stalls INTEGER NOT NULL DEFAULT 0,
  kind TEXT NOT NULL DEFAULT 'chat', parent TEXT REFERENCES sessions(id) ON DELETE CASCADE, depth INTEGER NOT NULL DEFAULT 0,
  silent INTEGER NOT NULL DEFAULT 0, schedule_id TEXT, workdir TEXT NOT NULL DEFAULT '', tools TEXT, goal TEXT, todo TEXT, digest INTEGER NOT NULL DEFAULT 1,
  created REAL NOT NULL DEFAULT (unixepoch('subsec')), updated REAL NOT NULL DEFAULT (unixepoch('subsec')));
CREATE INDEX IF NOT EXISTS sessions_profile ON sessions(profile_id, updated);
CREATE INDEX IF NOT EXISTS sessions_parent ON sessions(parent) WHERE parent IS NOT NULL;
CREATE INDEX IF NOT EXISTS sessions_schedule ON sessions(schedule_id) WHERE schedule_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS items(
  id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, body TEXT NOT NULL,
  created REAL NOT NULL DEFAULT (unixepoch('subsec')));
CREATE INDEX IF NOT EXISTS items_session ON items(session_id, id);
CREATE TABLE IF NOT EXISTS calls(
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, body TEXT NOT NULL,
  node TEXT, state TEXT NOT NULL DEFAULT 'new', answer TEXT,
  background INTEGER NOT NULL DEFAULT 0, created REAL NOT NULL DEFAULT (unixepoch('subsec')));
CREATE INDEX IF NOT EXISTS calls_open ON calls(session_id, background) WHERE state != 'done';
CREATE TABLE IF NOT EXISTS inbox(
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS pictures(
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, type TEXT NOT NULL, data BLOB NOT NULL);
CREATE INDEX IF NOT EXISTS pictures_session ON pictures(session_id);
CREATE TABLE IF NOT EXISTS message_keys(session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, key TEXT NOT NULL, PRIMARY KEY(session_id, key));
CREATE VIRTUAL TABLE IF NOT EXISTS said USING fts5(text, content = '', contentless_delete = 1, tokenize = 'trigram');
CREATE TABLE IF NOT EXISTS schedules(
  id TEXT PRIMARY KEY, profile_id TEXT NOT NULL, title TEXT NOT NULL, plan TEXT NOT NULL, task TEXT NOT NULL, command INTEGER NOT NULL,
  node TEXT, model TEXT, workdir TEXT NOT NULL DEFAULT '', next REAL, last REAL, last_session TEXT, skipped REAL,
  created REAL NOT NULL DEFAULT (unixepoch('subsec')));
CREATE TABLE IF NOT EXISTS audit(
  id INTEGER PRIMARY KEY, call_id TEXT NOT NULL, session_id TEXT, node TEXT NOT NULL, name TEXT NOT NULL, arguments TEXT NOT NULL,
  created REAL NOT NULL DEFAULT (unixepoch('subsec')), ended REAL);
CREATE INDEX IF NOT EXISTS audit_call ON audit(call_id);
CREATE TABLE IF NOT EXISTS digests(session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE, upto INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS spending(day TEXT PRIMARY KEY, usd REAL NOT NULL);
CREATE TABLE IF NOT EXISTS peers(fingerprint TEXT PRIMARY KEY, role TEXT NOT NULL, name TEXT NOT NULL UNIQUE);
";

/// One entry of a chat. Only ever appended.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Item {
    User { text: String, #[serde(default, skip_serializing_if = "Vec::is_empty")] pictures: Vec<String> },
    Assistant { text: String, #[serde(default)] reasoning: String, #[serde(default)] calls: Vec<Call>, #[serde(default)] usage: Value,
        /// The reply as the provider wants it back.
        #[serde(default, skip_serializing_if = "Value::is_null")] native: Value },
    /// The pictures are ids, for `Store::pictures`.
    ToolResult { call_id: String, content: String, #[serde(default, skip_serializing_if = "Vec::is_empty")] pictures: Vec<String> },
    /// A background command has ended.
    Job { call_id: String, content: String },
    /// Another agent has said something, or come to its end.
    Agent { session_id: String, content: String },
    /// The goal is not reached yet.
    Goal { text: String },
    /// Stands for everything before the entry `from`, except the first request.
    Summary { text: String, from: i64 },
    /// Shown to the user, not sent to the model.
    Notice { text: String },
}

impl Item {
    pub fn user(text: impl Into<String>) -> Self { Item::User { text: text.into(), pictures: vec![] } }

    /// What the model is told in the place of the user, though the user did not say it.
    pub fn told(&self) -> Option<String> {
        match self {
            Item::Job { content, .. } => Some(format!("[A background command has ended. This is not from the user.]\n{content}")),
            Item::Agent { session_id, content } => Some(format!("[From agent {}. This is not from the user.]\n{content}", crate::tools::short(session_id))),
            Item::Goal { text } => Some(format!("[This is not from the user.]\n{text}")),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Call {
    /// Ours, unique for ever: the node uses it to run the call only once.
    pub id: String,
    /// The model's own id, repeated to it with the result.
    pub model_id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Idle,
    Running,
    /// Asked to stop; open calls are being cancelled.
    Stopping,
    /// Gave up, or crashed the core too often. Continues when the user says so.
    Paused,
}

impl State {
    fn text(self) -> &'static str {
        match self { State::Idle => "idle", State::Running => "running", State::Stopping => "stopping", State::Paused => "paused" }
    }
    fn parse(s: &str) -> Self {
        match s { "running" => State::Running, "stopping" => State::Stopping, "paused" => State::Paused, _ => State::Idle }
    }
}

/// Where a chat comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Chat,
    /// Started by another chat, its parent.
    Agent,
    Schedule,
    /// A scheduled command, without a model.
    Command,
}

impl Kind {
    fn text(self) -> &'static str { match self { Kind::Chat => "chat", Kind::Agent => "agent", Kind::Schedule => "schedule", Kind::Command => "command" } }
    fn parse(s: &str) -> Self { match s { "agent" => Kind::Agent, "schedule" => Kind::Schedule, "command" => Kind::Command, _ => Kind::Chat } }
}

/// What a chat works towards on its own, one reply after the other.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Goal {
    pub text: String,
    pub state: GoalState,
    /// Replies judged so far, and how many there may be.
    pub rounds: u32,
    pub max_rounds: u32,
    /// Why it is in this state, or what is missing.
    #[serde(default)]
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GoalState { Active, Reached, Paused }

#[derive(Clone, Debug, Serialize)]
pub struct Schedule {
    pub id: String,
    pub profile_id: String,
    pub title: String,
    /// Five fields of cron, or a date and time.
    pub plan: String,
    /// What to ask for, or the command.
    pub task: String,
    pub command: bool,
    pub node: Option<String>,
    pub model: Option<String>,
    pub workdir: String,
    /// None when it will not run again.
    pub next: Option<f64>,
    pub last: Option<f64>,
    pub last_session: Option<String>,
    /// When it was due but the run before had not ended.
    pub skipped: Option<f64>,
}

fn schedule(r: &Row) -> rusqlite::Result<Schedule> {
    Ok(Schedule { id: r.get(0)?, profile_id: r.get(1)?, title: r.get(2)?, plan: r.get(3)?, task: r.get(4)?, command: r.get(5)?, node: r.get(6)?, model: r.get(7)?,
        workdir: r.get(8)?, next: r.get(9)?, last: r.get(10)?, last_session: r.get(11)?, skipped: r.get(12)? })
}
const SCHEDULE: &str = "SELECT id, profile_id, title, plan, task, command, node, model, workdir, next, last, last_session, skipped FROM schedules";

#[derive(Clone, Debug, Default, Serialize)]
pub struct Session {
    pub id: String,
    pub profile_id: String,
    pub title: Option<String>,
    pub model: String,
    /// How hard it thinks; None for the model's own way.
    pub effort: Option<String>,
    pub node: String,
    #[serde(skip)]
    pub system: String,
    pub state: State,
    pub kind: Kind,
    pub parent: Option<String>,
    #[serde(skip)]
    pub depth: u32,
    pub schedule_id: Option<String>,
    /// Where commands run and relative paths start. Empty for the home folder.
    pub workdir: String,
    /// The only tools it has; None for all.
    pub tools: Option<Vec<String>>,
    pub goal: Option<Goal>,
    pub todo: Option<Value>,
    /// Whether what is learned in it may go into the long memory by itself.
    pub digest: bool,
    /// It waits for the user to answer a question.
    pub asking: bool,
    /// Seconds since 1970.
    pub created: f64,
    pub updated: f64,
}

/// Whether a chat came to rest, and which other was told of it.
pub enum Rest { No, Yes(Option<(String, Item)>) }

#[derive(Serialize)]
pub struct Hit { pub session_id: String, pub title: Option<String>, pub item_id: i64, pub kind: String, pub text: String }

#[derive(Serialize)]
pub struct Stored { pub id: i64, pub created: f64, pub item: Item }

pub struct OpenCall {
    pub call: Call,
    pub node: Option<String>,
    /// The node may have seen it.
    pub sent: bool,
}

fn json<T: serde::de::DeserializeOwned>(r: &Row, n: usize) -> rusqlite::Result<Option<T>> {
    r.get::<_, Option<String>>(n)?.map(|t| serde_json::from_str(&t).map_err(|e| rusqlite::Error::FromSqlConversionFailure(n, rusqlite::types::Type::Text, e.into()))).transpose()
}

fn session(r: &Row) -> rusqlite::Result<Session> {
    Ok(Session { id: r.get(0)?, profile_id: r.get(1)?, title: r.get(2)?, model: r.get(3)?, node: r.get(4)?, system: r.get(5)?,
        state: State::parse(&r.get::<_, String>(6)?), created: r.get(7)?, updated: r.get(8)?, effort: r.get(9)?, kind: Kind::parse(&r.get::<_, String>(10)?),
        parent: r.get(11)?, depth: r.get(12)?, schedule_id: r.get(13)?, workdir: r.get(14)?, tools: json(r, 15)?, goal: json(r, 16)?, todo: json(r, 17)?, digest: r.get(18)?, asking: r.get(19)? })
}
const SESSION: &str = "SELECT id, profile_id, title, model, node, system, state, created, updated, effort, kind, parent, depth, schedule_id, workdir, tools, goal, todo, digest,
    EXISTS(SELECT 1 FROM calls WHERE session_id = sessions.id AND background = 0 AND state != 'done' AND answer IS NULL AND json_extract(body, '$.name') = 'clarify') AS asking FROM sessions";

fn insert(c: &Connection, s: &Session) -> Result<bool> {
    let tools = s.tools.as_ref().map(serde_json::to_string).transpose()?;
    Ok(c.execute("INSERT OR IGNORE INTO sessions(id, profile_id, title, model, node, system, effort, kind, parent, depth, schedule_id, workdir, tools, digest) VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![s.id, s.profile_id, s.title, s.model, s.node, s.system, s.effort, s.kind.text(), s.parent, s.depth, s.schedule_id, s.workdir, tools, s.digest])? == 1)
}

/// Put a message into the inbox of a chat, which starts to work unless it is paused.
fn drop_in(c: &Connection, id: &str, item: &Item) -> Result<()> {
    c.execute("INSERT INTO inbox(session_id, body) VALUES(?, ?)", params![id, serde_json::to_string(item)?])?;
    c.execute("UPDATE sessions SET state = 'running', stalls = 0 WHERE id = ? AND state = 'idle'", [id])?;
    Ok(())
}

/// Tell the chat that started this one, if there is one and it wants to know. Returns that chat and what it was told.
fn tell_parent(c: &Connection, id: &str, content: String) -> Result<Option<(String, Item)>> {
    let parent: Option<String> = c.query_row("SELECT parent FROM sessions WHERE id = ? AND silent = 0", [id], |r| r.get(0)).optional()?.flatten();
    let Some(parent) = parent else { return Ok(None) };
    let item = Item::Agent { session_id: id.into(), content };
    drop_in(c, &parent, &item)?;
    Ok(Some((parent, item)))
}

fn open_reply(c: &Connection, id: &str, node: &str, item: &Item) -> Result<i64> {
    let row = append(c, id, item)?;
    let Item::Assistant { calls, .. } = item else { bail!("not a reply") };
    for call in calls {
        let asked: Value = serde_json::from_str(&call.arguments).unwrap_or_default();
        let target = asked["node"].as_str().filter(|n| !n.is_empty()).unwrap_or(node);
        c.execute("INSERT INTO calls(id, session_id, body, node) VALUES(?, ?, ?, ?)", params![call.id, id, serde_json::to_string(call)?, target])?;
    }
    Ok(row)
}

fn append(c: &Connection, id: &str, item: &Item) -> Result<i64> {
    c.execute("INSERT INTO items(session_id, body) VALUES(?, ?)", params![id, serde_json::to_string(item)?])?;
    let row = c.last_insert_rowid();
    // Tool output is left out: it made most of the old search index and found mostly noise.
    if let Item::User { text, .. } | Item::Assistant { text, .. } = item && !text.is_empty() {
        c.execute("INSERT INTO said(rowid, text) VALUES(?, ?)", params![row, text])?;
    }
    // Any new entry is progress, so the crash counter starts over.
    c.execute("UPDATE sessions SET stalls = 0, updated = unixepoch('subsec') WHERE id = ?", [id])?;
    Ok(row)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let c = Connection::open(path)?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.pragma_update(None, "synchronous", "FULL")?; // a released call must never be forgotten here
        c.pragma_update(None, "foreign_keys", true)?;
        c.execute_batch(SCHEMA)?;
        Ok(Store(Arc::new(Mutex::new(c))))
    }

    /// One transaction, off the async threads.
    async fn write<T: Send + 'static>(&self, f: impl FnOnce(&Connection) -> Result<T> + Send + 'static) -> Result<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut c = db.lock().unwrap();
            let t = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let out = f(&t)?;
            t.commit()?;
            Ok(out)
        }).await?
    }

    /// A new chat, with its first message if there is one. A second time with the same id changes nothing.
    pub async fn create(&self, s: Session, first: Option<Item>) -> Result<bool> {
        self.write(move |c| {
            if !insert(c, &s)? { return Ok(false) }
            if let Some(i) = first { drop_in(c, &s.id, &i)? }
            Ok(true)
        }).await
    }

    pub async fn session(&self, id: &str) -> Result<Option<Session>> {
        let id = id.to_string();
        self.write(move |c| Ok(c.query_row(&format!("{SESSION} WHERE id = ?"), [id], session).optional()?)).await
    }

    /// A new chat `s` with the history of `from` up to a finished reply. False when `upto` is not one.
    pub async fn fork(&self, from: &str, upto: i64, s: Session) -> Result<bool> {
        let from = from.to_string();
        self.write(move |c| {
            let rows: Vec<(i64, f64, String)> = c.prepare("SELECT id, created, body FROM items WHERE session_id = ? AND id <= ? ORDER BY id")?
                .query_map(params![from, upto], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            let whole = rows.last().filter(|r| r.0 == upto).map(|r| serde_json::from_str(&r.2)).transpose()?;
            if !matches!(whole, Some(Item::Assistant { ref calls, .. }) if calls.is_empty()) { return Ok(false) }
            insert(c, &s)?;
            // Pictures go with their chat, so the new one needs its own.
            let copy = |all: &mut Vec<String>| -> Result<()> {
                for p in all {
                    let new = uuid::Uuid::new_v4().to_string();
                    c.execute("INSERT INTO pictures(id, session_id, type, data) SELECT ?, ?, type, data FROM pictures WHERE id = ?", params![new, s.id, &*p])?;
                    *p = new;
                }
                Ok(())
            };
            let mut numbers = HashMap::new();
            for (id, created, body) in rows {
                let mut item: Item = serde_json::from_str(&body)?;
                match &mut item {
                    Item::User { pictures, .. } | Item::ToolResult { pictures, .. } => copy(pictures)?,
                    Item::Summary { from, .. } => *from = *numbers.get(from).context("a summary of nothing")?,
                    _ => {}
                }
                let new = append(c, &s.id, &item)?;
                c.execute("UPDATE items SET created = ? WHERE id = ?", params![created, new])?;
                numbers.insert(id, new);
            }
            Ok(true)
        }).await
    }

    pub async fn add_picture(&self, chat: &str, p: Picture) -> Result<String> {
        let (chat, id) = (chat.to_string(), uuid::Uuid::new_v4().to_string());
        self.write(move |c| { c.execute("INSERT INTO pictures(id, session_id, type, data) VALUES(?, ?, ?, ?)", params![id, chat, p.r#type, p.data])?; Ok(id) }).await
    }

    /// How many of these pictures belong to the chat.
    pub async fn own_pictures(&self, chat: &str, ids: Vec<String>) -> Result<usize> {
        let chat = chat.to_string();
        self.write(move |c| { let mut n = 0; for id in ids { n += c.query_row("SELECT count(*) FROM pictures WHERE id = ? AND session_id = ?", params![id, chat], |r| r.get::<_, usize>(0))?; } Ok(n) }).await
    }

    /// What replies since `since` took, summed by day, chat and model.
    pub async fn usage(&self, since: f64) -> Result<Vec<Value>> {
        let rows: Vec<(f64, [String; 4], Option<String>, [f64; 4])> = self.write(move |c| Ok(c.prepare("SELECT i.created, s.id, s.profile_id, s.kind, coalesce(json_extract(i.body, '$.usage.model'), s.model), s.title,
            coalesce(json_extract(i.body, '$.usage.prompt_tokens'), 0), coalesce(json_extract(i.body, '$.usage.prompt_tokens_details.cached_tokens'), 0), coalesce(json_extract(i.body, '$.usage.completion_tokens'), 0), coalesce(json_extract(i.body, '$.usage.cost'), 0)
            FROM items i JOIN sessions s ON s.id = i.session_id WHERE i.created >= ? AND json_extract(i.body, '$.kind') = 'assistant' AND json_extract(i.body, '$.usage') IS NOT NULL")?
            .query_map([since], |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?], r.get(5)?, [r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?])))?.collect::<rusqlite::Result<_>>()?)).await?;
        let mut all: std::collections::BTreeMap<(String, [String; 4]), (Option<String>, u64, [f64; 4])> = Default::default();
        for (created, of, title, n) in rows {
            let one = all.entry((crate::when::clock(created)[..10].into(), of)).or_insert((title, 0, [0.0; 4]));
            one.1 += 1;
            for (sum, n) in one.2.iter_mut().zip(n) { *sum += n }
        }
        Ok(all.into_iter().map(|((day, [id, profile, kind, model]), (title, replies, [prompt, cached, completion, cost]))| serde_json::json!({"day": day, "session_id": id, "profile_id": profile, "kind": kind, "model": model,
            "title": title, "replies": replies, "prompt_tokens": prompt as u64, "cached_tokens": cached as u64, "completion_tokens": completion as u64, "cost": cost})).collect())
    }

    /// The newest `limit` chats of a profile that were last used before `before`.
    pub async fn sessions(&self, profile: &str, before: f64, limit: u32) -> Result<Vec<Session>> {
        let profile = profile.to_string();
        self.write(move |c| Ok(c.prepare(&format!("{SESSION} WHERE profile_id = ? AND parent IS NULL AND updated < ? ORDER BY updated DESC LIMIT ?"))?
            .query_map(params![profile, before, limit], session)?.collect::<rusqlite::Result<_>>()?)).await
    }

    pub async fn change(&self, id: &str, title: Option<String>, model: Option<String>, node: Option<String>, effort: Option<String>) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| Ok(c.execute("UPDATE sessions SET title = coalesce(?, title), model = coalesce(?, model), node = coalesce(?, node), effort = nullif(coalesce(?, effort), '') WHERE id = ?",
            params![title, model, node, effort, id])? == 1)).await
    }

    /// A new title in place of `old`. False when somebody has changed it meanwhile.
    pub async fn retitle(&self, id: &str, old: String, new: String) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| Ok(c.execute("UPDATE sessions SET title = ? WHERE id = ? AND title = ?", params![new, id, old])? == 1)).await
    }

    pub async fn children(&self, id: &str) -> Result<Vec<Session>> {
        let id = id.to_string();
        self.write(move |c| Ok(c.prepare(&format!("{SESSION} WHERE parent = ? ORDER BY created"))?.query_map([id], session)?.collect::<rusqlite::Result<_>>()?)).await
    }

    /// Whether something it started is still running, whose end it will be told.
    pub async fn waits(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM calls WHERE session_id = ?1 AND background = 1 AND state != 'done')
            OR EXISTS(SELECT 1 FROM sessions WHERE parent = ?1 AND silent = 0 AND state IN ('running', 'stopping'))", [id], |r| r.get(0))?)).await
    }

    /// From now on its parent hears of it, or no longer.
    pub async fn silence(&self, id: &str, silent: bool) -> Result<()> {
        let id = id.to_string();
        self.write(move |c| { c.execute("UPDATE sessions SET silent = ? WHERE id = ?", params![silent, id])?; Ok(()) }).await
    }

    /// Set the goal, and with it what the chat is told next.
    pub async fn set_goal(&self, id: &str, goal: Option<Goal>, tell: Option<Item>) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| {
            let text = goal.map(|g| serde_json::to_string(&g)).transpose()?;
            if c.execute("UPDATE sessions SET goal = ? WHERE id = ?", params![text, id])? == 0 { return Ok(false) }
            if let Some(i) = tell { drop_in(c, &id, &i)? }
            Ok(true)
        }).await
    }

    pub async fn set_todo(&self, id: &str, todo: Value) -> Result<()> {
        let id = id.to_string();
        self.write(move |c| { c.execute("UPDATE sessions SET todo = ? WHERE id = ?", params![todo.to_string(), id])?; Ok(()) }).await
    }

    /// Answer a question of the model. False when it is not waiting for one.
    pub async fn answer(&self, call: &str, text: String) -> Result<bool> {
        let call = call.to_string();
        self.write(move |c| Ok(c.execute("UPDATE calls SET answer = ? WHERE id = ? AND state != 'done' AND answer IS NULL AND json_extract(body, '$.name') = 'clarify'", params![text, call])? == 1)).await
    }

    pub async fn answered(&self, call: &str) -> Result<Option<String>> {
        let call = call.to_string();
        self.write(move |c| Ok(c.query_row("SELECT answer FROM calls WHERE id = ?", [call], |r| r.get(0)).optional()?.flatten())).await
    }

    pub async fn add_schedule(&self, s: Schedule) -> Result<()> {
        self.write(move |c| {
            c.execute("INSERT OR IGNORE INTO schedules(id, profile_id, title, plan, task, command, node, model, workdir, next) VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![s.id, s.profile_id, s.title, s.plan, s.task, s.command, s.node, s.model, s.workdir, s.next])?;
            Ok(())
        }).await
    }

    pub async fn remove_schedule(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| Ok(c.execute("DELETE FROM schedules WHERE id = ?", [id])? == 1)).await
    }

    /// Of one profile, or all.
    pub async fn schedules(&self, profile: Option<&str>) -> Result<Vec<Schedule>> {
        let profile = profile.map(String::from);
        self.write(move |c| Ok(c.prepare(&format!("{SCHEDULE} WHERE ?1 IS NULL OR profile_id = ?1 ORDER BY created"))?.query_map([profile], schedule)?.collect::<rusqlite::Result<_>>()?)).await
    }

    /// Start a run that is due, as the chat `s`, and say when the next is. None when it no longer is due, or when the
    /// run before has not ended; that is noted.
    pub async fn fire(&self, due: Schedule, s: Session, first: Item, next: Option<f64>, now: f64) -> Result<bool> {
        self.write(move |c| {
            if c.execute("UPDATE schedules SET next = ? WHERE id = ? AND next IS ?", params![next, due.id, due.next])? == 0 { return Ok(false) }
            let busy: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE schedule_id = ? AND state IN ('running', 'stopping'))", [&due.id], |r| r.get(0))?;
            if busy { c.execute("UPDATE schedules SET skipped = ? WHERE id = ?", params![now, due.id])?; return Ok(false) }
            insert(c, &s)?;
            match &first {
                Item::Assistant { .. } => { open_reply(c, &s.id, &s.node, &first)?; c.execute("UPDATE sessions SET state = 'running' WHERE id = ?", [&s.id])?; }
                _ => drop_in(c, &s.id, &first)?,
            }
            c.execute("UPDATE schedules SET last = ?, last_session = ? WHERE id = ?", params![now, s.id, due.id])?;
            Ok(true)
        }).await
    }

    /// Commands and other calls that went to nodes, newest first. They stay when their chat is deleted.
    pub async fn audit(&self, node: Option<String>, before: i64, limit: u32) -> Result<Vec<Value>> {
        self.write(move |c| Ok(c.prepare("SELECT id, call_id, session_id, node, name, arguments, created, ended FROM audit WHERE (?1 IS NULL OR node = ?1) AND id < ?2 ORDER BY id DESC LIMIT ?3")?
            .query_map(params![node, before, limit], |r| Ok(serde_json::json!({"id": r.get::<_, i64>(0)?, "call_id": r.get::<_, String>(1)?, "session_id": r.get::<_, Option<String>>(2)?, "node": r.get::<_, String>(3)?,
                "name": r.get::<_, String>(4)?, "arguments": r.get::<_, String>(5)?, "created": r.get::<_, f64>(6)?, "ended": r.get::<_, Option<f64>>(7)?})))?.collect::<rusqlite::Result<_>>()?)).await
    }

    /// Something a user did on a node through a UI.
    pub async fn audit_ui(&self, id: &str, node: &str, name: &str, arguments: String) -> Result<()> {
        let v = [id.to_string(), node.to_string(), name.to_string(), arguments];
        self.write(move |c| { c.execute("INSERT INTO audit(call_id, node, name, arguments) VALUES(?, ?, ?, ?)", v)?; Ok(()) }).await
    }

    /// Chats nobody has used since `before`, with something said that no digest covers: the chat, the last digested
    /// entry and the newest.
    pub async fn undigested(&self, before: f64) -> Result<Vec<(Session, i64, i64)>> {
        self.write(move |c| {
            let sql = format!("SELECT * FROM ({SESSION} WHERE kind = 'chat' AND digest = 1 AND state IN ('idle', 'paused') AND updated < ?) s
                JOIN (SELECT session_id, max(id) AS last FROM items GROUP BY session_id) i ON i.session_id = s.id LEFT JOIN digests d ON d.session_id = s.id WHERE last > coalesce(d.upto, 0) ORDER BY s.updated");
            Ok(c.prepare(&sql)?.query_map([before], |r| Ok((session(r)?, r.get::<_, Option<i64>>("upto")?.unwrap_or(0), r.get("last")?)))?.collect::<rusqlite::Result<_>>()?)
        }).await
    }

    pub async fn digested(&self, id: &str, upto: i64, day: String, usd: f64) -> Result<()> {
        let id = id.to_string();
        self.write(move |c| {
            c.execute("INSERT OR REPLACE INTO digests(session_id, upto) VALUES(?, ?)", params![id, upto])?;
            c.execute("INSERT INTO spending(day, usd) VALUES(?1, ?2) ON CONFLICT(day) DO UPDATE SET usd = usd + ?2", params![day, usd])?;
            Ok(())
        }).await
    }

    pub async fn spent(&self, day: String) -> Result<f64> {
        self.write(move |c| Ok(c.query_row("SELECT usd FROM spending WHERE day = ?", [day], |r| r.get(0)).optional()?.unwrap_or(0.0))).await
    }

    /// With the agents it started. Not while one of them works.
    pub async fn delete(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| {
            const TREE: &str = "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT s.id FROM sessions s JOIN tree t ON s.parent = t.id)";
            if c.query_row(&format!("{TREE} SELECT EXISTS(SELECT 1 FROM sessions WHERE id IN tree AND state IN ('running', 'stopping'))"), [&id], |r| r.get(0))? { return Ok(false) }
            c.execute(&format!("{TREE} DELETE FROM said WHERE rowid IN (SELECT id FROM items WHERE session_id IN tree)"), [&id])?;
            Ok(c.execute("DELETE FROM sessions WHERE id = ?", [&id])? == 1)
        }).await
    }

    pub async fn items(&self, id: &str, after: i64) -> Result<Vec<Stored>> { self.some_items(id, after, i64::MAX, u32::MAX).await }

    /// The last `limit` entries between `after` and `before`, oldest first.
    pub async fn some_items(&self, id: &str, after: i64, before: i64, limit: u32) -> Result<Vec<Stored>> {
        let id = id.to_string();
        self.write(move |c| {
            let mut q = c.prepare("SELECT * FROM (SELECT id, created, body FROM items WHERE session_id = ? AND id > ? AND id < ? ORDER BY id DESC LIMIT ?) ORDER BY id")?;
            let rows = q.query_map(params![id, after, before, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter().map(|(id, created, b)| Ok(Stored { id, created, item: serde_json::from_str(&b)? })).collect()
        }).await
    }

    /// What was said, in the chats of one profile, newest first.
    /// In all chats of a profile, or in `chat` only.
    pub async fn search(&self, profile: &str, chat: Option<&str>, words: &str, limit: u32) -> Result<Vec<Hit>> {
        let (profile, chat, words) = (profile.to_string(), chat.map(String::from), words.trim().to_string());
        self.write(move |c| {
            let terms: Vec<&str> = words.split_whitespace().collect();
            if terms.is_empty() { return Ok(vec![]) }
            // The index knows runs of three characters; shorter terms, common in Japanese, are looked for in what it finds.
            let long: Vec<String> = terms.iter().filter(|t| t.chars().count() >= 3).map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect();
            let sql = format!("SELECT s.id, s.title, i.id, json_extract(i.body, '$.text') AS text, json_extract(i.body, '$.kind') FROM items i JOIN sessions s ON s.id = i.session_id
                WHERE CASE WHEN ?4 IS NULL THEN s.profile_id = ?1 ELSE s.id = ?4 END AND json_extract(i.body, '$.kind') IN ('user', 'assistant') {} {} ORDER BY i.id DESC LIMIT ?2",
                if long.is_empty() { "AND ?3 = ''" } else { "AND i.id IN (SELECT rowid FROM said WHERE said MATCH ?3)" },
                (0..terms.len()).map(|n| format!("AND instr(lower(text), lower(?{})) > 0 ", n + 5)).collect::<String>());
            let match_ = long.join(" AND ");
            let mut p: Vec<&dyn rusqlite::ToSql> = vec![&profile, &limit, &match_, &chat];
            p.extend(terms.iter().map(|t| t as &dyn rusqlite::ToSql));
            let hits = c.prepare(&sql)?.query_map(&p[..], |r| Ok(Hit { session_id: r.get(0)?, title: r.get(1)?, item_id: r.get(2)?, kind: r.get(4)?, text: around(&r.get::<_, String>(3)?, terms[0]) }))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(hits)
        }).await
    }

    pub async fn append(&self, id: &str, item: Item) -> Result<i64> {
        let id = id.to_string();
        self.write(move |c| append(c, &id, &item)).await
    }

    /// A message for the chat, delivered before its next model call. A repeated `key` is the same message sent again.
    pub async fn post(&self, id: &str, item: Item, key: Option<String>) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| {
            if let Some(k) = key && c.execute("INSERT OR IGNORE INTO message_keys(session_id, key) VALUES(?, ?)", params![id, k])? == 0 { return Ok(false) }
            if let Item::User { text, .. } = &item {
                // Who writes instead of picking an answer has answered.
                c.execute("UPDATE calls SET answer = '[the user wrote a message instead; it follows]' WHERE session_id = ? AND state != 'done' AND answer IS NULL AND json_extract(body, '$.name') = 'clarify'", [&id])?;
                if !text.trim().is_empty() { c.execute("UPDATE sessions SET title = ? WHERE id = ? AND title IS NULL", params![crate::engine::first_line(text, 60), id])?; }
                c.execute("UPDATE sessions SET state = 'running', stalls = 0 WHERE id = ? AND state = 'paused'", [&id])?;
            }
            drop_in(c, &id, &item)?;
            Ok(true)
        }).await
    }

    /// Posted, but not yet in the history.
    pub async fn waiting(&self, id: &str) -> Result<Vec<Item>> {
        let id = id.to_string();
        self.write(move |c| {
            let rows: Vec<String> = c.prepare("SELECT body FROM inbox WHERE session_id = ? ORDER BY id")?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            rows.iter().map(|b| Ok(serde_json::from_str(b)?)).collect()
        }).await
    }

    /// Continue a paused chat as it is.
    pub async fn unpause(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| Ok(c.execute("UPDATE sessions SET state = 'running', stalls = 0 WHERE id = ? AND state = 'paused'", [id])? == 1)).await
    }

    /// Move the inbox into the history.
    pub async fn claim(&self, id: &str) -> Result<Vec<(i64, Item)>> {
        let id = id.to_string();
        self.write(move |c| {
            let bodies: Vec<String> = c.prepare("SELECT body FROM inbox WHERE session_id = ? ORDER BY id")?
                .query_map([&id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let mut out = vec![];
            for b in bodies {
                let item: Item = serde_json::from_str(&b)?;
                out.push((append(c, &id, &item)?, item));
            }
            c.execute("DELETE FROM inbox WHERE session_id = ?", [id])?;
            Ok(out)
        }).await
    }

    /// The model's reply and the calls it opens, together.
    pub async fn reply(&self, id: &str, item: Item, node: &str) -> Result<i64> {
        let (id, node) = (id.to_string(), node.to_string());
        self.write(move |c| open_reply(c, &id, &node, &item)).await
    }

    pub async fn open_calls(&self, id: &str) -> Result<Vec<OpenCall>> {
        let id = id.to_string();
        self.write(move |c| {
            let mut q = c.prepare("SELECT body, node, state FROM calls WHERE session_id = ? AND state != 'done' AND background = 0 ORDER BY rowid")?;
            let rows = q.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter().map(|(b, node, state)| Ok(OpenCall { call: serde_json::from_str(&b)?, node, sent: state == "sent" })).collect()
        }).await
    }

    /// Answer a call at once and let it run on. Nothing has been started yet; `jobs` says what to start.
    pub async fn background(&self, id: &str, call: &str, content: String) -> Result<(i64, Item)> {
        let (id, call) = (id.to_string(), call.to_string());
        self.write(move |c| {
            if c.execute("UPDATE calls SET background = 1 WHERE id = ? AND state = 'new' AND background = 0", [&call])? != 1 { bail!("call {call} has begun already") }
            let item = Item::ToolResult { call_id: call, content, pictures: vec![] };
            Ok((append(c, &id, &item)?, item))
        }).await
    }

    /// Background commands that have not ended, with their chat and when they began.
    pub async fn jobs(&self) -> Result<Vec<(String, f64, OpenCall)>> {
        self.write(move |c| {
            let mut q = c.prepare("SELECT session_id, created, body, node, state FROM calls WHERE background = 1 AND state != 'done' ORDER BY rowid")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?, r.get::<_, String>(4)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter().map(|(id, created, b, node, state)| Ok((id, created, OpenCall { call: serde_json::from_str(&b)?, node, sent: state == "sent" }))).collect()
        }).await
    }

    /// A background command has ended. Unless the model knows already, its chat is told, and goes on. False when the
    /// chat is gone.
    pub async fn finish_job(&self, id: &str, item: Item, tell: bool) -> Result<bool> {
        let Item::Job { call_id, .. } = &item else { bail!("not the end of a job") };
        let (id, call) = (id.to_string(), call_id.clone());
        self.write(move |c| {
            if c.execute("UPDATE calls SET state = 'done' WHERE id = ? AND state != 'done'", [&call])? != 1 { return Ok(false) }
            c.execute("UPDATE audit SET ended = unixepoch('subsec') WHERE call_id = ?", [&call])?;
            if tell { drop_in(c, &id, &item)? }
            Ok(true)
        }).await
    }

    /// It may have begun from now on. `node`: on a node, which is noted for good.
    pub async fn sent(&self, call: &str, node: bool) -> Result<()> {
        let call = call.to_string();
        self.write(move |c| {
            if c.execute("UPDATE calls SET state = 'sent' WHERE id = ? AND state = 'new'", [&call])? == 1 && node {
                c.execute("INSERT INTO audit(call_id, session_id, node, name, arguments) SELECT id, session_id, coalesce(node, ''), json_extract(body, '$.name'), json_extract(body, '$.arguments') FROM calls WHERE id = ?", [call])?;
            }
            Ok(())
        }).await
    }

    pub async fn finish_call(&self, id: &str, call: &str, content: String, pictures: Vec<Picture>) -> Result<(i64, Item)> {
        let (id, call) = (id.to_string(), call.to_string());
        self.write(move |c| {
            if c.execute("UPDATE calls SET state = 'done' WHERE id = ? AND state != 'done'", [&call])? != 1 { bail!("call {call} already has a result") }
            c.execute("UPDATE audit SET ended = unixepoch('subsec') WHERE call_id = ?", [&call])?;
            let mut ids = vec![];
            for (n, p) in pictures.into_iter().enumerate() {
                ids.push(format!("{call}-{n}"));
                c.execute("INSERT INTO pictures(id, session_id, type, data) VALUES(?, ?, ?, ?)", params![ids[n], id, p.r#type, p.data])?;
            }
            let item = Item::ToolResult { call_id: call, content, pictures: ids };
            Ok((append(c, &id, &item)?, item))
        }).await
    }

    pub async fn pictures(&self, ids: Vec<String>) -> Result<HashMap<String, Picture>> {
        self.write(move |c| {
            let mut q = c.prepare("SELECT type, data FROM pictures WHERE id = ?")?;
            let mut all = HashMap::new();
            for id in ids { if let Some(p) = q.query_row([&id], |r| Ok(Picture { r#type: r.get(0)?, data: r.get(1)? })).optional()? { all.insert(id, p); } }
            Ok(all)
        }).await
    }

    pub async fn set_system(&self, id: &str, system: String) -> Result<()> {
        let id = id.to_string();
        self.write(move |c| { c.execute("UPDATE sessions SET system = ? WHERE id = ? AND system = ''", params![system, id])?; Ok(()) }).await
    }

    pub async fn set_state(&self, id: &str, state: State) -> Result<()> {
        let id = id.to_string();
        self.write(move |c| { c.execute("UPDATE sessions SET state = ? WHERE id = ?", params![state.text(), id])?; Ok(()) }).await
    }

    /// Give up until the user, or its parent, says to go on. Returns the parent and what it was told.
    pub async fn pause(&self, id: &str, why: String) -> Result<Option<(String, Item)>> {
        let id = id.to_string();
        self.write(move |c| {
            c.execute("UPDATE sessions SET state = 'paused' WHERE id = ?", [&id])?;
            tell_parent(c, &id, format!("[gave up: {why}]"))
        }).await
    }

    /// Idle, unless something arrived in the meantime. An agent has come to its end with that, unless it waits for
    /// something of its own; its parent gets the last it said.
    pub async fn rest(&self, id: &str, stopped: bool) -> Result<Rest> {
        let id = id.to_string();
        self.write(move |c| {
            if c.execute("UPDATE sessions SET state = 'idle' WHERE id = ?1 AND NOT EXISTS(SELECT 1 FROM inbox WHERE session_id = ?1)", [&id])? == 0 { return Ok(Rest::No) }
            let waits: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM calls WHERE session_id = ?1 AND background = 1 AND state != 'done') OR EXISTS(SELECT 1 FROM sessions WHERE parent = ?1 AND silent = 0 AND state IN ('running', 'stopping'))", [&id], |r| r.get(0))?;
            if waits && !stopped { return Ok(Rest::Yes(None)) }
            let said: Option<String> = c.query_row("SELECT json_extract(body, '$.text') FROM items WHERE session_id = ? AND json_extract(body, '$.kind') = 'assistant' AND json_extract(body, '$.text') != '' ORDER BY id DESC LIMIT 1", [&id], |r| r.get(0)).optional()?;
            let said = said.unwrap_or_else(|| "[it said nothing]".into());
            Ok(Rest::Yes(tell_parent(c, &id, if stopped { format!("[stopped by the user; the last it said:]\n{said}") } else { said })?))
        }).await
    }

    pub async fn stop(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.write(move |c| Ok(c.execute("UPDATE sessions SET state = 'stopping' WHERE id = ? AND state = 'running'", [id])? == 1)).await
    }

    /// Chats that were at work when the core went away. One that got nowhere in `limit` starts in a row is
    /// paused instead: it may be what brings the core down.
    pub async fn interrupted(&self, limit: u32) -> Result<(Vec<String>, Vec<String>)> {
        self.write(move |c| {
            c.execute("UPDATE sessions SET stalls = stalls + 1 WHERE state IN ('running', 'stopping')", [])?;
            let ids = |sql: &str| -> Result<Vec<String>> { Ok(c.prepare(sql)?.query_map([limit], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?) };
            let paused = ids("SELECT id FROM sessions WHERE state IN ('running', 'stopping') AND stalls > ?")?;
            c.execute("UPDATE sessions SET state = 'paused' WHERE state IN ('running', 'stopping') AND stalls > ?", [limit])?;
            Ok((ids("SELECT id FROM sessions WHERE state IN ('running', 'stopping') AND stalls <= ?")?, paused))
        }).await
    }

    /// These chats have been running for a while, so they are not what stopped the core.
    pub async fn settled(&self, ids: Vec<String>) -> Result<()> {
        self.write(move |c| { for id in ids { c.execute("UPDATE sessions SET stalls = 0 WHERE id = ?", [id])?; } Ok(()) }).await
    }

    pub async fn distrust(&self, role: &str, name: &str) -> Result<bool> {
        let v = [role.to_string(), name.to_string()];
        self.write(move |c| Ok(c.execute("DELETE FROM peers WHERE role = ? AND name = ?", v)? == 1)).await
    }

    pub async fn peers(&self, role: &str) -> Result<Vec<(String, String)>> {
        let role = role.to_string();
        self.write(move |c| Ok(c.prepare("SELECT name, fingerprint FROM peers WHERE role = ? ORDER BY name")?.query_map([role], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)).await
    }

    pub async fn trust(&self, role: &str, name: &str, fingerprint: &str) -> Result<()> {
        let v = [fingerprint.to_string(), role.to_string(), name.to_string()];
        self.write(move |c| { c.execute("INSERT OR REPLACE INTO peers(fingerprint, role, name) VALUES(?, ?, ?)", v)?; Ok(()) }).await
    }

    /// (role, name) of a key. Called inside the TLS handshake, so it does not wait for a thread.
    pub fn peer(&self, fingerprint: &str) -> Option<(String, String)> {
        self.0.lock().unwrap().query_row("SELECT role, name FROM peers WHERE fingerprint = ?", [fingerprint], |r| Ok((r.get(0)?, r.get(1)?))).ok()
    }
}

/// The part of `text` around the first place that has `term`.
fn around(text: &str, term: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let at = text.to_lowercase().find(&term.to_lowercase()).map_or(0, |b| text.to_lowercase()[..b].chars().count());
    let (from, to) = (at.saturating_sub(60), (at + 140).min(chars.len()));
    chars[from.min(to)..to].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn chat() -> Store {
        let s = Store::open(Path::new(":memory:")).unwrap();
        s.create(Session { id: "s".into(), profile_id: "default".into(), model: "m".into(), node: "n".into(), ..Default::default() }, None).await.unwrap();
        s
    }
    fn user(t: &str) -> Item { Item::user(t) }

    #[tokio::test]
    async fn a_message_that_arrives_while_finishing_keeps_the_chat_running() {
        let s = chat().await;
        assert!(s.post("s", user("one"), Some("k".into())).await.unwrap());
        assert!(!s.post("s", user("one"), Some("k".into())).await.unwrap());
        s.claim("s").await.unwrap();
        s.post("s", user("two"), None).await.unwrap();
        assert!(matches!(s.rest("s", false).await.unwrap(), Rest::No));
        s.claim("s").await.unwrap();
        assert!(matches!(s.rest("s", false).await.unwrap(), Rest::Yes(None)));
        assert_eq!(s.items("s", 0).await.unwrap().into_iter().map(|x| x.item).collect::<Vec<_>>(), [user("one"), user("two")]);
    }

    #[tokio::test]
    async fn a_chat_that_never_gets_further_is_paused_and_progress_resets_the_count() {
        let s = chat().await;
        s.post("s", user("x"), None).await.unwrap();
        for _ in 0..2 { assert_eq!(s.interrupted(2).await.unwrap().0, ["s"]) }
        s.append("s", Item::Notice { text: "progress".into() }).await.unwrap();
        for _ in 0..2 { assert_eq!(s.interrupted(2).await.unwrap().0, ["s"]) }
        s.settled(vec!["s".into()]).await.unwrap();
        for _ in 0..2 { assert_eq!(s.interrupted(2).await.unwrap().0, ["s"]) }
        assert_eq!(s.interrupted(2).await.unwrap().1, ["s"]);
        assert_eq!(s.session("s").await.unwrap().unwrap().state, State::Paused);
    }

    #[tokio::test]
    async fn a_call_gets_one_result() {
        let s = chat().await;
        let call = Call { id: "c".into(), model_id: "m".into(), name: "terminal".into(), arguments: r#"{"node":"other"}"#.into() };
        s.reply("s", Item::Assistant { text: String::new(), reasoning: String::new(), calls: vec![call], usage: Value::Null, native: Value::Null }, "n").await.unwrap();
        assert_eq!(s.open_calls("s").await.unwrap()[0].node.as_deref(), Some("other"));
        let (_, item) = s.finish_call("s", "c", "ok".into(), vec![Picture { r#type: "image/png".into(), data: vec![1, 2] }]).await.unwrap();
        assert_eq!(item, Item::ToolResult { call_id: "c".into(), content: "ok".into(), pictures: vec!["c-0".into()] });
        assert_eq!(s.pictures(vec!["c-0".into(), "none".into()]).await.unwrap()["c-0"].data, [1, 2]);
        assert!(s.finish_call("s", "c", "again".into(), vec![]).await.is_err());
        assert!(s.open_calls("s").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_finds_short_japanese_words_and_forgets_deleted_chats() {
        let s = chat().await;
        for t in ["Proxmoxの設定を変えた", "SQLite の WAL 設定", "nothing"] { s.append("s", user(t)).await.unwrap(); }
        s.append("s", Item::ToolResult { call_id: "c".into(), content: "設定 in output".into(), pictures: vec![] }).await.unwrap();
        let find = async |w: &str| s.search("default", None, w, 9).await.unwrap().into_iter().map(|h| h.text).collect::<Vec<_>>();
        assert_eq!(find("設定").await, ["SQLite の WAL 設定", "Proxmoxの設定を変えた"]);
        assert_eq!(find("proxmox 設定").await, ["Proxmoxの設定を変えた"]);
        assert_eq!(find("50% \"x").await.len(), 0);
        assert!(s.search("other", None, "設定", 9).await.unwrap().is_empty());
        s.set_state("s", State::Running).await.unwrap();
        assert!(!s.delete("s").await.unwrap());
        s.set_state("s", State::Idle).await.unwrap();
        assert!(s.delete("s").await.unwrap());
        assert!(find("設定").await.is_empty());
    }

    #[tokio::test]
    async fn the_end_of_a_background_command_wakes_its_chat_once() {
        let s = chat().await;
        let call = Call { id: "c".into(), model_id: "m".into(), name: "terminal".into(), arguments: "{}".into() };
        s.reply("s", Item::Assistant { text: String::new(), reasoning: String::new(), calls: vec![call], usage: Value::Null, native: Value::Null }, "n").await.unwrap();
        s.background("s", "c", "started".into()).await.unwrap();
        assert!(s.background("s", "c", "started".into()).await.is_err());
        assert!(s.open_calls("s").await.unwrap().is_empty());
        assert_eq!(s.jobs().await.unwrap().iter().map(|j| (&*j.0, j.2.sent)).collect::<Vec<_>>(), [("s", false)]);
        s.sent("c", true).await.unwrap();
        assert!(s.jobs().await.unwrap()[0].2.sent);
        let end = || Item::Job { call_id: "c".into(), content: "ok".into() };
        assert!(s.finish_job("s", end(), true).await.unwrap());
        assert!(!s.finish_job("s", end(), true).await.unwrap());
        assert_eq!((s.waiting("s").await.unwrap(), s.session("s").await.unwrap().unwrap().state), (vec![end()], State::Running));
        assert!(s.jobs().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_agent_reports_once_when_nothing_of_its_own_runs_and_wakes_its_parent() {
        let s = chat().await;
        let child = || Session { id: "c".into(), parent: Some("s".into()), kind: Kind::Agent, profile_id: "default".into(), model: "m".into(), node: "n".into(), ..Default::default() };
        assert!(s.create(child(), Some(user("task"))).await.unwrap());
        assert!(!s.create(child(), Some(user("task"))).await.unwrap()); // the same call, made again after a crash
        assert_eq!(s.claim("c").await.unwrap().len(), 1);
        let call = Call { id: "j".into(), model_id: "m".into(), name: "terminal".into(), arguments: "{}".into() };
        s.reply("c", Item::Assistant { text: "wait".into(), reasoning: String::new(), calls: vec![call], usage: Value::Null, native: Value::Null }, "n").await.unwrap();
        s.background("c", "j", "started".into()).await.unwrap();
        assert!(s.waits("s").await.unwrap() && !s.delete("s").await.unwrap());
        assert!(matches!(s.rest("c", false).await.unwrap(), Rest::Yes(None)));
        s.finish_job("c", Item::Job { call_id: "j".into(), content: "ok".into() }, true).await.unwrap();
        s.claim("c").await.unwrap();
        s.append("c", Item::Assistant { text: "result".into(), reasoning: String::new(), calls: vec![], usage: Value::Null, native: Value::Null }).await.unwrap();
        let Rest::Yes(Some((parent, item))) = s.rest("c", false).await.unwrap() else { panic!() };
        assert_eq!((&*parent, &item), ("s", &Item::Agent { session_id: "c".into(), content: "result".into() }));
        assert_eq!((s.waiting("s").await.unwrap(), s.session("s").await.unwrap().unwrap().state), (vec![item], State::Running));
        s.silence("c", true).await.unwrap();
        assert!(s.pause("c", "x".into()).await.unwrap().is_none());
        s.claim("s").await.unwrap();
        s.rest("s", false).await.unwrap();
        assert!(s.delete("s").await.unwrap() && s.session("c").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_schedule_runs_once_when_due_and_not_beside_itself() {
        let s = chat().await;
        let plan = Schedule { id: "p".into(), profile_id: "default".into(), title: "t".into(), plan: "* * * * *".into(), task: "x".into(), command: false, node: None, model: None, workdir: String::new(), next: Some(10.0), last: None, last_session: None, skipped: None };
        s.add_schedule(plan.clone()).await.unwrap();
        s.add_schedule(plan).await.unwrap();
        let run = |id: &str| Session { id: id.into(), schedule_id: Some("p".into()), kind: Kind::Schedule, profile_id: "default".into(), model: "m".into(), node: "n".into(), ..Default::default() };
        let due = s.schedules(None).await.unwrap().remove(0);
        assert!(s.fire(due.clone(), run("1"), user("x"), Some(70.0), 11.0).await.unwrap());
        assert!(!s.fire(due, run("2"), user("x"), Some(70.0), 11.0).await.unwrap());
        let due = s.schedules(Some("default")).await.unwrap().remove(0);
        assert!(!s.fire(due, run("2"), user("x"), Some(130.0), 71.0).await.unwrap());
        let now = s.schedules(None).await.unwrap().remove(0);
        assert_eq!((now.next, now.last, now.last_session.as_deref(), now.skipped), (Some(130.0), Some(11.0), Some("1"), Some(71.0)));
        assert!(s.session("2").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_fork_keeps_the_history_and_stands_alone() {
        let s = chat().await;
        let reply = |t: &str| Item::Assistant { text: t.into(), reasoning: String::new(), calls: vec![], usage: serde_json::json!({"prompt_tokens": 5, "model": "a/b"}), native: Value::Null };
        let p = s.add_picture("s", Picture { r#type: "image/png".into(), data: vec![7] }).await.unwrap();
        assert_eq!((s.own_pictures("s", vec![p.clone(), "x".into()]).await.unwrap(), s.own_pictures("t", vec![p.clone()]).await.unwrap()), (1, 0));
        let first = s.append("s", Item::User { text: "look".into(), pictures: vec![p.clone()] }).await.unwrap();
        s.append("s", Item::Summary { text: "sum".into(), from: first }).await.unwrap();
        let done = s.append("s", reply("one")).await.unwrap();
        let later = s.append("s", user("two")).await.unwrap();
        let new = || Session { id: "f".into(), profile_id: "default".into(), model: "m".into(), node: "n".into(), ..Default::default() };
        assert!(!s.fork("s", later, new()).await.unwrap() && !s.fork("other", done, new()).await.unwrap() && s.session("f").await.unwrap().is_none());
        assert!(s.fork("s", done, new()).await.unwrap());
        assert_eq!(s.some_items("s", 0, later, 2).await.unwrap().iter().map(|i| i.id).collect::<Vec<_>>(), [done - 1, done]);
        s.delete("s").await.unwrap();
        let items = s.items("f", 0).await.unwrap();
        let (Item::User { pictures, .. }, Item::Summary { from, .. }) = (&items[0].item, &items[1].item) else { panic!() };
        assert_eq!((items.len(), *from, s.pictures(pictures.clone()).await.unwrap()[&pictures[0]].data.clone()), (3, items[0].id, vec![7]));
        assert_eq!(s.search("default", Some("f"), "look", 9).await.unwrap()[0].kind, "user");
        let u = s.usage(0.0).await.unwrap();
        assert_eq!((u.len(), &u[0]["model"], &u[0]["prompt_tokens"], &u[0]["replies"]), (1, &Value::from("a/b"), &Value::from(5), &Value::from(1)));
    }
}
