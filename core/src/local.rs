//! Tools that run in the core, not on a node.
//!
//! After a crash a call that was open is made again. Where that would do harm, the call is marked before it begins, and
//! is then not made again; where the id of the call names what it makes, a second time changes nothing.
use crate::{engine::{Engine, Event, first_line}, memory::Hindsight, nodes::pb::{Browser, Empty, Exec, RunRequest, Seen, Status, browser::Action, done::Result as Outcome, run_request::Op}, store::{Item, Kind, OpenCall, Schedule, Session, State}, tools::short, when::{self, Plan}};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub const NAMES: [&str; 19] = ["jobs", "clarify", "todo", "session_search", "node_list", "skills_list", "skill_view", "skill_manage", "memory", "recall", "retain", "reflect",
    "agent_spawn", "agent_send", "agent_list", "agent_stop", "schedule", "web_search", "web_extract"];

/// Those that change files of ours.
fn once(name: &str) -> bool { matches!(name, "memory" | "skill_manage") }

fn quoted(s: &str, windows: bool) -> String { format!("'{}'", s.replace('\'', if windows { "''" } else { "'\\''" })) }

impl Engine {
    pub async fn local(self: &Arc<Self>, s: &Session, open: &OpenCall, stop: &CancellationToken) -> Result<String> {
        let call = &open.call;
        let a: Value = serde_json::from_str(if call.arguments.trim().is_empty() { "{}" } else { &call.arguments }).context("the arguments are not valid JSON")?;
        if stop.is_cancelled() { bail!("stopped before it started") }
        if once(&call.name) {
            if open.sent { return Ok("[result unknown] the core stopped meanwhile. Check before doing it again.".into()) }
            self.store.sent(&call.id, false).await?;
        }
        tokio::select! {
            r = self.local_tool(s, open, &a) => r,
            _ = stop.cancelled() => Ok("[stopped by the user]".into()),
        }
    }

    async fn local_tool(self: &Arc<Self>, s: &Session, open: &OpenCall, a: &Value) -> Result<String> {
        let name = &*open.call.name;
        let given = |k: &str| a[k].as_str().filter(|t| !t.trim().is_empty());
        let text = |k: &str| given(k).with_context(|| format!("{name} needs {k}"));
        let shelf = self.config.shelf(&s.profile_id);
        match name {
            "jobs" => self.about_jobs(&s.id, a).await,
            "clarify" => self.clarify(&s.id, &open.call.id).await,
            "todo" => {
                let list = a["todos"].as_array().context("todo needs todos")?;
                ensure!(list.iter().all(|t| t["content"].is_string()), "each needs content");
                self.store.set_todo(&s.id, a["todos"].clone()).await?;
                self.send(&s.id, Event::Todo { todo: a["todos"].clone() });
                Ok(format!("[kept: {} of {} done]", list.iter().filter(|t| t["status"] == "done").count(), list.len()))
            }
            "session_search" => match given("session_id") {
                Some(id) => {
                    let of = self.store.session(id).await?.filter(|o| o.profile_id == s.profile_id).with_context(|| format!("there is no chat {id}"))?;
                    let from = a["from"].as_i64().unwrap_or(0);
                    let said: String = self.store.items(&of.id, from - 1).await?.iter().filter_map(|i| match &i.item {
                        Item::User { text, .. } => Some(("USER", text)), Item::Assistant { text, .. } if !text.is_empty() => Some(("ASSISTANT", text)), _ => None }.map(|(who, t)| format!("[{}] {who}: {}\n", i.id, first_part(t, 2_000)))).take(30).collect();
                    Ok(if said.is_empty() { "[nothing said from there on]".into() } else { said })
                }
                None => {
                    let hits = self.store.search(&s.profile_id, None, text("query")?, a["limit"].as_u64().unwrap_or(20).min(50) as u32).await?;
                    Ok(if hits.is_empty() { "[nothing found]".into() } else { hits.iter().map(|h| format!("chat {} \"{}\", entry {}: {}\n", h.session_id, h.title.as_deref().unwrap_or(""), h.item_id, h.text.replace('\n', " "))).collect() })
                }
            },
            "node_list" => {
                let on = self.nodes_text();
                let off: Vec<String> = self.store.peers("node").await?.into_iter().map(|p| p.0).filter(|n| self.nodes.about(n).is_none()).collect();
                Ok(format!("{on}{}", if off.is_empty() { String::new() } else { format!("Not connected: {}\n", off.join(", ")) }))
            }
            "skills_list" => Ok(shelf.list(given("query").unwrap_or_default())),
            "skill_view" => shelf.view(text("name")?, given("file")),
            "skill_manage" => shelf.manage(text("action")?, text("name")?, given("file"), a["content"].as_str(), a["old"].as_str()),
            "memory" => shelf.note(text("action")?, a["target"].as_str().unwrap_or("memory"), given("text"), given("old")),
            "recall" => self.hindsight(s)?.recall(text("query")?).await,
            "reflect" => self.hindsight(s)?.reflect(text("query")?).await,
            "retain" => { self.hindsight(s)?.retain(&open.call.id, text("text")?, given("context").unwrap_or("said in a chat")).await?; Ok("[kept]".into()) }
            "web_search" => self.web.search(text("query")?).await,
            "web_extract" => {
                let (url, offset) = (text("url")?, a["offset"].as_u64().unwrap_or(0) as usize);
                match self.web.read(url, offset).await { Ok(t) => Ok(t), Err(e) => self.read_in_browser(s, &open.call.id, url, offset).await.map_err(|b| anyhow::anyhow!("{e:#}; and in a browser: {b:#}")) }
            }
            "schedule" => self.schedule(s, &open.call.id, a).await,
            "agent_spawn" => self.spawn(s, open, a).await,
            "agent_send" => {
                let said = text("text")?.to_string();
                let (to, item) = match (given("agent"), &s.parent) {
                    (None | Some("parent"), Some(parent)) => (parent.clone(), Item::Agent { session_id: s.id.clone(), content: said }),
                    (Some(id), _) => (self.child(s, id).await?.id, Item::user(said)),
                    (None, None) => bail!("agent_send needs agent"),
                };
                if s.parent.as_ref() != Some(&to) { self.store.silence(&to, false).await?; }
                self.post(&to, item, Some(open.call.id.clone())).await?;
                Ok("[sent; an answer comes as a message]".into())
            }
            "agent_list" => {
                let mut out = String::new();
                for c in self.store.children(&s.id).await? {
                    let items = self.store.items(&c.id, 0).await?;
                    let (mut asked, mut tokens, mut last) = (0, 0, "");
                    for i in &items { if let Item::Assistant { text, usage, .. } = &i.item { asked += 1; tokens += usage["completion_tokens"].as_u64().unwrap_or(0); if !text.is_empty() { last = text } } }
                    let state = if c.state == State::Idle && self.store.waits(&c.id).await? { "waits for its background commands".into() } else { json!(c.state).as_str().unwrap_or_default().to_string() };
                    out += &format!("{} {state}, {}, {asked} replies, {tokens} tokens written: {}\n  last: {}\n", short(&c.id), c.model, c.title.as_deref().unwrap_or(""), first_part(last, 300).replace('\n', " "));
                }
                Ok(if out.is_empty() { "[no agents]".into() } else { out })
            }
            "agent_stop" => {
                let c = self.child(s, text("agent")?).await?;
                self.store.silence(&c.id, true).await?;
                Ok(if self.stop(&c.id).await? { "[stopped]" } else { "[it was not at work]" }.into())
            }
            _ => bail!("there is no tool named {name}"),
        }
    }

    /// For pages that Blood Browser cannot read: in a browser that a node has for itself.
    async fn read_in_browser(&self, s: &Session, call: &str, url: &str, offset: usize) -> Result<String> {
        let mut nodes = self.nodes.connected();
        nodes.sort_by_key(|n| *n != s.node); // this chat's first
        let node = nodes.into_iter().find(|n| self.nodes.about(n).is_some_and(|m| m.own_browser)).context("no node has one")?;
        let act = async |step: u32, b: Browser| -> Result<Seen> {
            let id = format!("{call}-page{step}");
            let request = RunRequest { call_id: id.clone(), offset: 0, timeout_ms: 90_000, op: Some(Op::Browser(b)) };
            let (done, _) = self.nodes.run(&node, request, false, &self.store, &CancellationToken::new(), |_| {}).await?;
            self.nodes.release(&node, &id).await;
            match done.result { Some(Outcome::Seen(seen)) => Ok(seen), _ => bail!("{}", done.error) }
        };
        let mut seen = act(1, Browser { own: true, action: Some(Action::Open(url.into())), ..Default::default() }).await?;
        let tab = seen.tab.as_ref().map_or(0, |t| t.id);
        if offset > 0 { seen = act(2, Browser { tab, action: Some(Action::Read(offset as u32)), ..Default::default() }).await? }
        let _ = act(3, Browser { tab, action: Some(Action::Close(Empty {})), ..Default::default() }).await;
        let end = offset + seen.text.chars().count();
        Ok(format!("[read with a browser on {node}]\n{}{}", seen.text, if end < seen.length as usize { format!("\n[{end} of {} characters; read on with offset {end}]", seen.length) } else { String::new() }))
    }

    pub fn hindsight(&self, s: &Session) -> Result<Hindsight<'_>> {
        let (m, bank) = self.config.memory.as_ref().zip(self.config.profiles.get(&s.profile_id).and_then(|p| p.memory_bank.as_deref())).context("this profile has no long memory")?;
        Ok(Hindsight { http: &self.http, url: &m.url, key: m.key.as_deref(), bank })
    }

    /// Wait for the user, for as long as it takes.
    async fn clarify(&self, chat: &str, call: &str) -> Result<String> {
        self.send(chat, Event::Asking { asking: true });
        loop {
            let answered = self.answered.notified();
            tokio::pin!(answered);
            answered.as_mut().enable();
            if let Some(a) = self.store.answered(call).await? { self.send(chat, Event::Asking { asking: false }); return Ok(a) }
            answered.await;
        }
    }

    async fn child(&self, s: &Session, id: &str) -> Result<Session> {
        let mut found: Vec<Session> = self.store.children(&s.id).await?.into_iter().filter(|c| c.id.starts_with(id)).collect();
        ensure!(found.len() < 2, "{id} is more than one agent; give more of the id");
        found.pop().with_context(|| format!("there is no agent {id}; agent_list has them"))
    }

    async fn spawn(self: &Arc<Self>, s: &Session, open: &OpenCall, a: &Value) -> Result<String> {
        let given = |k: &str| a[k].as_str().filter(|t| !t.trim().is_empty()).map(String::from);
        let limits = &self.config.defaults.subagents;
        let id = open.call.id.clone(); // so that the same call makes the same agent
        let told = format!("[agent {} started. Its result comes as a message, which wakes you. Go on with other work, or end your turn if there is none; do not sleep or ask for it.]", short(&id));
        if self.store.session(&id).await?.is_some() { self.wake(&id); return Ok(told) }
        ensure!(s.depth < limits.max_depth, "an agent this deep cannot start another");
        let busy = self.store.children(&s.id).await?.iter().filter(|c| matches!(c.state, State::Running | State::Stopping)).count();
        ensure!(busy < limits.max_running as usize, "{busy} agents are at work already, which is the most; wait for one to end");
        let task = given("task").context("agent_spawn needs task")?;
        let model = given("model").unwrap_or_else(|| s.model.clone());
        self.config.provider(&model)?;
        let effort = given("effort").or_else(|| s.effort.clone());
        if let Some(e) = &effort { ensure!(crate::config::EFFORTS.contains(&&**e), "effort is one of {}", crate::config::EFFORTS.join(", ")) }
        let node = given("node").unwrap_or_else(|| s.node.clone());
        let tools: Option<Vec<String>> = match a["tools"].as_array() { Some(t) if !t.is_empty() => Some(t.iter().filter_map(|t| t.as_str().map(String::from)).collect()), _ => s.tools.clone() };
        let mut workdir = given("workdir").unwrap_or_else(|| s.workdir.clone());
        let mut branch = String::new();
        if a["worktree"] == true {
            ensure!(!workdir.is_empty(), "worktree needs workdir, the repository");
            (workdir, branch) = self.worktree(&id, &node, &workdir).await?;
        }
        let mut child = Session { id: id.clone(), profile_id: s.profile_id.clone(), title: Some(given("title").unwrap_or_else(|| first_line(&task, 60))), model, effort, node, kind: Kind::Agent,
            parent: Some(s.id.clone()), depth: s.depth + 1, workdir, tools, ..Default::default() };
        child.system = self.system(&child);
        let about = if branch.is_empty() { String::new() } else { format!("\nIt works in {} on the branch {branch}. Commit there is up to it; merging and removing the folder is up to you.", child.workdir) };
        let task = if branch.is_empty() { task } else { format!("{task}\n\n[You have a working copy of the repository to yourself: {}, on the branch {branch}. Commit your work there.]", child.workdir) };
        let node = child.node.clone();
        self.store.create(child, Some(Item::user(task))).await?;
        // Only now: until then a crash may ask for the same folder again.
        if !branch.is_empty() { self.nodes.release(&node, &format!("{id}-worktree")).await }
        self.send(&s.id, Event::Agent { session_id: id.clone() });
        self.wake(&id);
        Ok(told + &about)
    }

    /// A folder and a branch of its own for an agent, beside the repository.
    async fn worktree(&self, id: &str, node: &str, repository: &str) -> Result<(String, String)> {
        let windows = self.nodes.about(node).is_some_and(|m| m.os == "windows");
        let folder = format!("{}-{}", repository.trim_end_matches(['/', '\\']), short(id));
        let branch = format!("hermod/{}", short(id));
        // ~ is not looked at inside quotes.
        let home = |p: &str| match p.strip_prefix("~/") { Some(rest) => format!("$HOME/{rest}"), None => p.into() };
        let place = |p: &str| match home(p).strip_prefix("$HOME/") { Some(rest) => format!("\"$HOME\"/{}", quoted(rest, windows)), None => quoted(p, windows) };
        let command = if windows { format!("git -C {} worktree add -b {branch} {}", quoted(repository, true), quoted(&folder, true)) } else { format!("git -C {} worktree add -b {branch} {}", place(repository), place(&folder)) };
        let request = RunRequest { call_id: format!("{id}-worktree"), offset: 0, timeout_ms: 120_000, op: Some(Op::Exec(Exec { command, ..Default::default() })) };
        let (done, out) = self.nodes.run(node, request, false, &self.store, &CancellationToken::new(), |_| {}).await?;
        ensure!(done.status() == Status::Ok && done.exit_code == 0, "no worktree: {} {}", out.text().trim(), done.error);
        Ok((folder, branch))
    }

    async fn schedule(&self, s: &Session, call: &str, a: &Value) -> Result<String> {
        let given = |k: &str| a[k].as_str().filter(|t| !t.trim().is_empty()).map(String::from);
        match a["action"].as_str() {
            Some("add") => {
                let (task, command) = match (given("task"), given("command")) { (Some(t), None) => (t, false), (None, Some(c)) => (c, true), _ => bail!("schedule needs either task, for a model, or command") };
                let one = self.new_schedule(call, &s.profile_id, given("title"), &given("when").context("schedule needs when")?, task, command, given("node"), given("model"), given("workdir").unwrap_or_default())?;
                let next = one.next.map(when::clock).unwrap_or_default();
                self.store.add_schedule(one).await?;
                self.due.notify_one();
                Ok(format!("[schedule {} kept; first at {next}]", short(call)))
            }
            Some("list") => {
                let all: String = self.store.schedules(Some(&s.profile_id)).await?.iter().map(|x| format!("{} {} \"{}\", {}{}: {}\n", short(&x.id), x.plan, x.title,
                    x.next.map_or("over".into(), |n| format!("next at {}", when::clock(n))), x.last.map_or(String::new(), |l| format!(", last at {} as chat {}", when::clock(l), x.last_session.as_deref().unwrap_or(""))), first_line(&x.task, 100))).collect();
                Ok(if all.is_empty() { "[no schedules]".into() } else { all })
            }
            Some("remove") => {
                let id = given("id").context("remove needs id")?;
                let found: Vec<Schedule> = self.store.schedules(Some(&s.profile_id)).await?.into_iter().filter(|x| x.id.starts_with(&id)).collect();
                let [one] = &found[..] else { bail!("{} schedules have that id", found.len()) };
                self.store.remove_schedule(&one.id).await?;
                Ok("[removed]".into())
            }
            _ => bail!("schedule has the actions add, list and remove"),
        }
    }

    pub fn new_schedule(&self, id: &str, profile: &str, title: Option<String>, plan: &str, task: String, command: bool, node: Option<String>, model: Option<String>, workdir: String) -> Result<Schedule> {
        if let Some(m) = &model { self.config.provider(m)?; }
        let parsed = Plan::parse(plan)?;
        let next = parsed.next(when::now()).with_context(|| format!("{plan} is over already; it is {} now", when::clock(when::now())))?;
        Ok(Schedule { id: id.into(), profile_id: profile.into(), title: title.unwrap_or_else(|| first_line(&task, 60)), plan: parsed.text(plan), task, command, node, model, workdir, next: Some(next), last: None, last_session: None, skipped: None })
    }

    /// Start what is due, for ever.
    pub async fn keep_schedules(self: Arc<Self>) {
        loop {
            let soonest = match self.start_due().await { Ok(t) => t, Err(e) => { tracing::error!("schedules: {e:#}"); None } };
            let wait = soonest.map_or(30.0, |t| (t - when::now()).clamp(0.05, 30.0)); // the clock may be set meanwhile
            tokio::select! { _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}, _ = self.due.notified() => {} }
        }
    }

    async fn start_due(self: &Arc<Self>) -> Result<Option<f64>> {
        let mut soonest: Option<f64> = None;
        for one in self.store.schedules(None).await? {
            let Some(at) = one.next else { continue };
            let now = when::now();
            // What was missed while the core was away is made up for once.
            let next = if at <= now { let n = Plan::parse(&one.plan)?.next(now); if let Err(e) = self.fire(one, n, now).await { tracing::error!("schedule: {e:#}") } n } else { Some(at) };
            soonest = match (soonest, next) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) };
        }
        Ok(soonest)
    }

    pub async fn fire(self: &Arc<Self>, one: Schedule, next: Option<f64>, now: f64) -> Result<Option<String>> {
        let Some(p) = self.config.profiles.get(&one.profile_id) else { bail!("{}: there is no profile {}", one.title, one.profile_id) };
        let id = uuid::Uuid::new_v4().to_string();
        let mut s = Session { id: id.clone(), profile_id: one.profile_id.clone(), title: Some(one.title.clone()), model: one.model.clone().or_else(|| p.model.clone()).unwrap_or_else(|| self.config.defaults.model.clone()),
            effort: p.effort.clone().or_else(|| self.config.defaults.effort.clone()), node: one.node.clone().unwrap_or_else(|| p.node.clone()), kind: if one.command { Kind::Command } else { Kind::Schedule },
            schedule_id: Some(one.id.clone()), workdir: one.workdir.clone(), ..Default::default() };
        s.system = self.system(&s);
        let first = if one.command {
            let call = crate::store::Call { id: uuid::Uuid::new_v4().to_string(), model_id: "scheduled".into(), name: "terminal".into(), arguments: json!({"command": one.task, "timeout": 86_400}).to_string() };
            Item::Assistant { text: String::new(), reasoning: String::new(), calls: vec![call], usage: Value::Null, native: Value::Null }
        } else { Item::user(one.task.clone()) };
        let title = one.title.clone();
        if !self.store.fire(one, s, first, next, now).await? { tracing::warn!(title, "skipped: the run before has not ended"); return Ok(None) }
        tracing::info!(title, id, "scheduled");
        self.wake(&id);
        Ok(Some(id))
    }

    /// Put what was learned in chats that are over into the long memory, for ever.
    pub async fn keep_digests(self: Arc<Self>) {
        let Some(d) = &self.config.digest else { return };
        let idle = d.idle_hours * 3600.0;
        loop {
            tokio::time::sleep(Duration::from_secs_f64((idle / 4.0).clamp(1.0, 600.0))).await;
            if let Err(e) = self.digest_all(idle, d).await { tracing::warn!("digest: {e:#}") }
        }
    }

    async fn digest_all(&self, idle: f64, d: &crate::config::Digest) -> Result<()> {
        for (s, after, last) in self.store.undigested(when::now() - idle).await? {
            if self.hindsight(&s).is_err() { continue }
            if self.store.spent(when::today()).await? >= d.daily_budget_usd { return Ok(()) } // the rest is for tomorrow
            if let Err(e) = self.digest(&s, after, last, d).await { tracing::warn!(id = s.id, "digest: {e:#}") }
        }
        Ok(())
    }

    async fn digest(&self, s: &Session, after: i64, last: i64, d: &crate::config::Digest) -> Result<()> {
        let mut parts = vec![String::new()];
        let mut asked = false;
        for i in self.store.items(&s.id, after).await? {
            let line = match &i.item { Item::User { text, .. } => { asked = true; format!("[user] {}\n\n", crate::compact::ends(text, 6_000)) } Item::Assistant { text, .. } if !text.is_empty() => format!("[assistant] {}\n\n", crate::compact::ends(text, 6_000)), _ => continue };
            if parts.last().unwrap().len() + line.len() > 400_000 { parts.push(String::new()) }
            *parts.last_mut().unwrap() += &line;
        }
        let (mut facts, mut usd): (Vec<String>, f64) = (vec![], 0.0);
        let title = s.title.clone().unwrap_or_default();
        if asked && parts.iter().map(String::len).sum::<usize>() >= 400 {
            for p in parts {
                let known = if facts.is_empty() { String::new() } else { format!("Facts already extracted from earlier parts; do not repeat them:\n{}\n\n", facts.iter().map(|f| format!("- {f}\n")).collect::<String>()) };
                let (v, cost) = self.ask_json(&d.model, crate::memory::DIGEST, &format!("{known}Conversation ({title}):\n{p}")).await?;
                usd += cost;
                facts.extend(v["facts"].as_array().into_iter().flatten().filter_map(|f| f.as_str().map(|f| f.trim().to_string())).filter(|f| !f.is_empty()).take(8));
            }
            facts.truncate(12);
            if !facts.is_empty() { self.hindsight(s)?.retain_digest(&s.id, last, &title, s.updated, &facts).await? }
        }
        tracing::info!(id = s.id, facts = facts.len(), usd, "digested");
        self.store.digested(&s.id, last, when::today(), usd).await
    }
}

pub fn first_part(s: &str, most: usize) -> String { if s.chars().count() > most { s.chars().take(most).chain(['…']).collect() } else { s.into() } }
