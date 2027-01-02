//! One model reply from a Claude subscription, through the official `claude` program, unmodified.
//!
//! `claude` is given our system prompt, our history and the names of our tools, but none of its own, and answers once.
//! Running the tools and keeping the history stay with us. It would try more on its own, such as a second request after
//! a bad one, so its requests go through a relay on this machine that lets one pass.
use crate::{nodes::pb::Picture, provider::{Delta, Failure, Seen, Window, see}, store::{Call, Item}};
use axum::{Router, body::Body, extract::{Request, State}, http::HeaderMap, response::Response, routing::any};
use base64::Engine;
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::{Path, PathBuf}, process::Stdio, sync::{Arc, Mutex}, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines}, process::ChildStdout};

const API: &str = "https://api.anthropic.com";
/// How `claude` names the tools of ours.
const PREFIX: &str = "mcp__hermod__";
const SILENCE: Duration = Duration::from_secs(300);
/// A mod for `claude`. It would put a note with the user's email address after the newest message, which is often the
/// output of a tool, and models take it for an attack there.
const NO_EMAIL: [(&str, &str); 3] = [
    (".claude-plugin/plugin.json", r#"{"name": "hermod-no-email", "version": "1.0.0", "description": "Leaves the email address of the account out of what the model reads"}"#),
    ("hooks/hooks.json", r#"{"modules": ["./register.js"]}"#),
    ("hooks/register.js", "export function register(on) {\n  on('prompt.context', ($, e, next) => next({ ...e, blocks: e.blocks?.filter(b => b.name !== 'userEmail') }))\n}\n"),
];

/// Our name of a tool. Claude sees it with the prefix, and drops all or part of that at times.
pub fn plain(name: &str) -> &str { name.strip_prefix(PREFIX).or(name.strip_prefix("mcp__")).unwrap_or(name) }

pub struct Claude<'a> { pub command: &'a str, pub config_dir: Option<&'a Path>, pub work: &'a Path, pub seen: &'a Seen }

/// What the API said to the one request that was let through.
#[derive(Default)]
struct Passed { asked: bool, status: u16, error: String }

#[derive(Clone)]
struct Relay { http: reqwest::Client, passed: Arc<Mutex<Passed>>, seen: Seen }

async fn relay(State(r): State<Relay>, request: Request) -> Response {
    let refuse = |status: u16, message: &str| Response::builder().status(status).header("content-type", "application/json")
        .body(Body::from(json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}).to_string())).unwrap();
    let path = request.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default();
    if !path.starts_with("/v1/messages") || path.contains("count_tokens") { return refuse(404, "not here") }
    {
        let mut p = r.passed.lock().unwrap();
        // After a 401 it renews its login, which it shares with the user's own, and may ask once more.
        if p.asked && p.status != 401 { return refuse(400, "one request at a time") }
        *p = Passed { asked: true, ..Default::default() };
    }
    let (parts, body) = request.into_parts();
    let mut headers: HeaderMap = parts.headers;
    for h in ["host", "connection", "content-length", "transfer-encoding", "accept-encoding"] { headers.remove(h); }
    let Ok(body) = axum::body::to_bytes(body, 256 << 20).await else { return refuse(400, "unreadable") };
    let body = match serde_json::from_slice(&body) { Ok(mut v) => { move_mark(&mut v); axum::body::Bytes::from(v.to_string()) } Err(_) => body };
    let answer = match r.http.post(format!("{API}{path}")).headers(headers).body(body).send().await {
        Ok(a) => a,
        Err(e) => { let e = format!("cannot reach Anthropic: {e}"); r.passed.lock().unwrap().error = e.clone(); return refuse(502, &e) }
    };
    r.passed.lock().unwrap().status = answer.status().as_u16();
    see(&r.seen, windows(answer.headers()));
    let mut out = Response::builder().status(answer.status());
    for (k, v) in answer.headers() { if !["connection", "transfer-encoding", "content-length"].contains(&k.as_str()) { out = out.header(k, v); } }
    if answer.status().is_success() { return out.body(Body::from_stream(answer.bytes_stream().map_err(std::io::Error::other))).unwrap() }
    let body = answer.bytes().await.unwrap_or_default();
    let v: Value = serde_json::from_slice(&body).unwrap_or_default();
    r.passed.lock().unwrap().error = v["error"]["message"].as_str().map_or_else(|| String::from_utf8_lossy(&body).chars().take(500).collect(), String::from);
    out.body(Body::from(body)).unwrap()
}

/// `claude` puts notes that hold for one request only, such as the date, around the newest message, and marks the end
/// of those as the point up to which the API should remember. The next request has them elsewhere, so nothing of the
/// chat would ever be read from the cache. The mark belongs on the last thing that stays: the end of the reply before.
/// Only the mark moves; what is said stays as it is.
fn move_mark(request: &mut Value) {
    let Some(messages) = request["messages"].as_array_mut() else { return };
    let Some(newest) = messages.iter().rposition(|m| m["role"] == "user") else { return };
    let (past, now) = messages.split_at_mut(newest);
    let last = past.iter_mut().rev().find_map(|m| m["content"].as_array_mut()?.iter_mut().rev().find(|b| !matches!(b["type"].as_str(), None | Some("thinking" | "redacted_thinking"))));
    let Some(last) = last else { return };
    let mut mark = None;
    for b in now.iter_mut().filter_map(|m| m["content"].as_array_mut()).flatten() { if let Some(m) = b.as_object_mut().and_then(|b| b.remove("cache_control")) { mark.get_or_insert(m); } }
    if let Some(m) = mark { last["cache_control"] = m }
}

/// Lists our tools to `claude` and never runs one: `hermod-core inert-mcp FILE`.
pub fn inert_mcp(path: &str) -> anyhow::Result<()> {
    let tools: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    for line in std::io::stdin().lines() {
        let row: Value = serde_json::from_str(&line?)?;
        let result = match row["method"].as_str() {
            Some("initialize") => json!({"protocolVersion": row["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "hermod", "version": env!("CARGO_PKG_VERSION")}}),
            Some("tools/list") => json!({"tools": tools}),
            Some("tools/call") => json!({"isError": true, "content": [{"type": "text", "text": "Hermod runs the tools, not this."}]}),
            _ => json!({}),
        };
        if !row["id"].is_null() { println!("{}", json!({"jsonrpc": "2.0", "id": row["id"], "result": result})); }
    }
    Ok(())
}

/// Without `[1m]`, `claude` sends no more than the smaller window even to models that read more.
pub fn context(model: &str) -> u64 { if model.ends_with("[1m]") { 1_000_000 } else { 200_000 } }

fn text(t: impl Into<String>) -> Value { json!({"type": "text", "text": t.into()}) }

fn picture(p: Option<&Picture>) -> Value {
    p.map_or_else(|| text(crate::provider::LEFT_OUT), |p| json!({"type": "image", "source": {"type": "base64", "media_type": p.r#type, "data": base64::prelude::BASE64_STANDARD.encode(&p.data)}}))
}

/// The windows of the plan, from the head of an answer.
fn windows(h: &HeaderMap) -> Vec<Window> {
    let n = |k: String| h.get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<f64>().ok());
    [("5h", 300), ("7d", 10_080)].into_iter().filter_map(|(w, minutes)| Some(Window { minutes, used: n(format!("anthropic-ratelimit-unified-{w}-utilization"))?, resets: n(format!("anthropic-ratelimit-unified-{w}-reset")) })).collect()
}

/// The history as messages of the API, users and assistants in turn.
fn frames(items: &[Item], pictures: &HashMap<String, Picture>) -> Vec<Value> {
    let results: HashMap<&str, (&str, &Vec<String>)> = items.iter().filter_map(|i| match i { Item::ToolResult { call_id, content, pictures } => Some((&**call_id, (&**content, pictures))), _ => None }).collect();
    let mut out: Vec<Value> = vec![];
    fn say(out: &mut Vec<Value>, mut blocks: Vec<Value>) {
        match out.last_mut() {
            Some(m) if m["role"] == "user" => m["content"].as_array_mut().unwrap().append(&mut blocks),
            _ => out.push(json!({"role": "user", "content": blocks})),
        }
    }
    let id = |c: &Call| c.model_id.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-', "_");
    for item in items {
        match item {
            Item::User { text: t, pictures: with } => say(&mut out, with.iter().map(|p| picture(pictures.get(p))).chain((!t.is_empty() || with.is_empty()).then(|| text(t))).collect()),
            Item::Assistant { text: t, calls, native, .. } => {
                if native["from"] == "claude" { out.push(native["message"].clone()) } else {
                    let mut blocks = if t.trim().is_empty() { vec![] } else { vec![text(t.trim())] };
                    blocks.extend(calls.iter().map(|c| json!({"type": "tool_use", "id": id(c), "name": format!("{PREFIX}{}", c.name), "input": serde_json::from_str::<Value>(&c.arguments).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))})));
                    if blocks.is_empty() { continue }
                    out.push(json!({"role": "assistant", "content": blocks}));
                }
                if calls.is_empty() { continue }
                say(&mut out, calls.iter().map(|c| {
                    let (content, with) = results.get(&*c.id).copied().map_or(("[no result]", &[][..]), |(t, p)| (t, p));
                    let mut blocks = vec![text(content)];
                    blocks.extend(with.iter().map(|p| picture(pictures.get(p))));
                    json!({"type": "tool_result", "tool_use_id": id(c), "content": blocks})
                }).collect());
            }
            Item::ToolResult { .. } | Item::Notice { .. } | Item::Summary { .. } => {}
            told => if let Some(t) = told.told() { say(&mut out, vec![text(t)]) }
        }
    }
    out
}

/// The same for every request of a chat, for `claude` puts it near the start of what it sends, and a change there
/// would make the API read everything anew.
fn session(system: &str, first: &Value) -> uuid::Uuid {
    let h = Sha256::digest(format!("{system}\0{first}"));
    uuid::Builder::from_random_bytes(h[..16].try_into().unwrap()).into_uuid()
}

async fn next(lines: &mut Lines<BufReader<ChildStdout>>) -> Result<Option<Value>, Failure> {
    let line = tokio::time::timeout(SILENCE, lines.next_line()).await.map_err(|_| Failure::new("claude stopped answering", true))?.map_err(|e| Failure::new(e, true))?;
    line.map(|l| serde_json::from_str(&l).map_err(|_| Failure::new(format!("claude said something unexpected: {}", l.chars().take(300).collect::<String>()), false))).transpose()
}

pub async fn reply(http: &reqwest::Client, c: Claude<'_>, model: &str, effort: Option<&str>, system: &str, items: &[Item], pictures: &HashMap<String, Picture>, tools: &[Value], delta: impl Fn(Delta)) -> Result<Item, Failure> {
    let fatal = |what: &str, e: &dyn std::fmt::Display| Failure::new(format!("{what}: {e}"), false);
    let frames = frames(items, pictures);
    let first = frames.first().cloned().unwrap_or_default();

    let passed = Arc::new(Mutex::new(Passed::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| fatal("no port", &e))?;
    let base = format!("http://{}", listener.local_addr().map_err(|e| fatal("no port", &e))?);
    let app = Router::new().fallback(any(relay)).layer(axum::extract::DefaultBodyLimit::disable()).with_state(Relay { http: http.clone(), passed: passed.clone(), seen: c.seen.clone() });
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(listener, app).await }));

    // The working folder is part of what is sent, so it stays the same. The files of this request are elsewhere.
    std::fs::create_dir_all(c.work).map_err(|e| fatal("cannot create a folder for claude", &e))?;
    let files = tempfile::tempdir().map_err(|e| fatal("no temporary folder", &e))?;
    let write = |name: &str, data: String| -> Result<PathBuf, Failure> { let p = files.path().join(name); std::fs::write(&p, data).map_err(|e| fatal("cannot write", &e))?; Ok(p) };
    let mut command = tokio::process::Command::new(c.command);
    command.args(["-p", "--model", model, "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--include-partial-messages",
        "--tools", "", "--setting-sources", "", "--strict-mcp-config", "--disable-slash-commands", "--max-turns", "1", "--permission-mode", "dontAsk", "--no-session-persistence",
        "--session-id", &session(system, &first).to_string()]).arg("--system-prompt-file").arg(write("system.md", system.into())?);
    for folder in [".claude-plugin", "hooks"] { std::fs::create_dir_all(files.path().join("no-email").join(folder)).map_err(|e| fatal("cannot create a folder for claude", &e))?; }
    for (name, data) in NO_EMAIL { write(&format!("no-email/{name}"), data.into())?; }
    command.arg("--plugin-dir").arg(files.path().join("no-email"));
    if let Some(e) = effort { command.args(["--effort", e]); }
    if !tools.is_empty() {
        let list: Vec<Value> = tools.iter().map(|t| &t["function"]).map(|f| json!({"name": f["name"], "description": f["description"], "inputSchema": f["parameters"]})).collect();
        let me = std::env::current_exe().map_err(|e| fatal("where am I", &e))?;
        command.arg("--mcp-config").arg(json!({"mcpServers": {"hermod": {"command": me, "args": ["inert-mcp", write("tools.json", json!(list).to_string())?]}}}).to_string());
    }
    // Nothing of another claude or another account that this process may have been started from.
    for (k, _) in std::env::vars_os() { if let Some(k) = k.to_str() && (k.starts_with("CLAUDE") || k.starts_with("ANTHROPIC_")) && (k != "CLAUDE_CONFIG_DIR" || c.config_dir.is_some()) { command.env_remove(k); } }
    if let Some(d) = c.config_dir { command.env("CLAUDE_CONFIG_DIR", d); }
    for k in ["CLAUDE_CODE_DISABLE_AUTO_MEMORY", "CLAUDE_CODE_DISABLE_CLAUDE_MDS", "CLAUDE_CODE_DISABLE_FILE_MENTIONS", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "DISABLE_AUTO_COMPACT", "DISABLE_COMPACT"] { command.env(k, "1"); }
    command.env("ANTHROPIC_BASE_URL", &base).env("ENABLE_TOOL_SEARCH", "false").env("CLAUDE_CODE_MAX_RETRIES", "0").env("CLAUDE_CODE_TOTAL_TOKENS_REMINDER", "off");
    let mut child = command.current_dir(c.work).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()
        .map_err(|e| fatal(&format!("cannot start {}; is Claude Code installed?", c.command), &e))?;
    let (mut stdin, mut lines, mut stderr) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()).lines(), child.stderr.take().unwrap());
    let complaints = tokio::spawn(async move { let mut s = String::new(); let _ = stderr.read_to_string(&mut s).await; s });

    let last = frames.len().saturating_sub(1);
    'told: for (n, message) in frames.into_iter().enumerate() {
        let user = message["role"] == "user";
        let mut frame = json!({"type": message["role"], "message": message});
        if user { frame["text_not_typed"] = json!(true); if n < last { frame["shouldQuery"] = json!(false) } }
        if stdin.write_all(format!("{frame}\n").as_bytes()).await.is_err() { break } // it has ended; below is why
        // Each message of the past is confirmed by a result without a turn.
        if !user || n == last { continue }
        loop {
            let Some(v) = next(&mut lines).await? else { break 'told };
            if v["type"] != "result" { continue }
            if v["num_turns"] == 0 { break }
            return Err(Failure::new("claude did not take the history", false));
        }
    }
    drop(stdin);

    let (mut content, mut head, mut usage, mut stop) = (vec![], Value::Null, Value::Null, String::new());
    let (mut problem, mut kind, mut resets, mut cost) = (String::new(), String::new(), None, Value::Null);
    while let Some(v) = next(&mut lines).await? {
        match v["type"].as_str() {
            Some("stream_event") => {
                let e = &v["event"];
                match e["type"].as_str() {
                    Some("message_start") => usage = e["message"]["usage"].clone(),
                    Some("content_block_delta") => match e["delta"]["type"].as_str() {
                        Some("text_delta") => delta(Delta::Text(e["delta"]["text"].as_str().unwrap_or_default().into())),
                        Some("thinking_delta") => delta(Delta::Reasoning(e["delta"]["thinking"].as_str().unwrap_or_default().into())),
                        _ => {}
                    },
                    Some("message_delta") => {
                        stop = e["delta"]["stop_reason"].as_str().unwrap_or_default().into();
                        for (k, n) in e["usage"].as_object().into_iter().flatten() { if !n.is_null() { usage[k] = n.clone() } }
                    }
                    _ => {}
                }
            }
            Some("assistant") if v["error"].is_null() => {
                let mut m = v["message"].clone();
                content.append(m["content"].as_array_mut().unwrap_or(&mut vec![]));
                head = m;
            }
            Some("assistant") => {
                problem = v["message"]["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
                kind = v["error"].as_str().unwrap_or_default().into();
            }
            Some("rate_limit_event") if v["rate_limit_info"]["status"] == "rejected" => resets = v["rate_limit_info"]["resetsAt"].as_i64(),
            Some("result") => cost = v["total_cost_usd"].clone(), // at the prices of the API, also on a plan
            _ => {}
        }
    }
    let _ = child.wait().await;

    if stop.is_empty() || content.is_empty() {
        let p = std::mem::take(&mut *passed.lock().unwrap());
        let said = [&p.error, &problem].into_iter().find(|s| !s.is_empty()).cloned();
        let said = match said { Some(s) => s, None => complaints.await.unwrap_or_default().trim().chars().take(500).collect() };
        if let Some(t) = resets { return Err(Failure::new(format!("the limit of the Claude plan is reached; it is free again at {}. {said}", crate::when::clock(t as f64)), false)) }
        if kind == "authentication_failed" || p.status == 401 { return Err(Failure::new(format!("Claude Code is not signed in; run `claude auth login` where the core runs. {said}"), false)) }
        let too_long = said.to_lowercase().contains("too long");
        let retry = !too_long && (p.status == 0 && p.asked || p.status == 200 || p.status == 429 || p.status >= 500);
        return Err(Failure { too_long, ..Failure::new(if said.is_empty() { "claude ended without an answer".into() } else { format!("claude: {said}") }, retry) });
    }
    let calls: Vec<Call> = content.iter().filter(|b| b["type"] == "tool_use").map(|b| {
        let name = plain(b["name"].as_str().unwrap_or_default());
        Call { id: uuid::Uuid::new_v4().to_string(), model_id: b["id"].as_str().unwrap_or_default().into(), name: name.into(), arguments: b["input"].to_string() }
    }).collect();
    let of = |k: &str| content.iter().filter_map(|b| b[k].as_str()).collect::<Vec<_>>();
    let (text, reasoning) = (of("text").join("\n\n"), of("thinking").join("\n\n"));
    if stop == "max_tokens" && !calls.is_empty() { return Err(Failure::new("the reply reached the output limit inside a tool call", false)) }
    if stop == "refusal" && text.is_empty() && calls.is_empty() { return Err(Failure::new("Claude refused to answer", false)) }
    let n = |k: &str| usage[k].as_u64().unwrap_or(0);
    let read = n("cache_read_input_tokens");
    let total = n("input_tokens") + n("cache_creation_input_tokens") + read;
    // Its size is not kept: `claude` would judge the length of the chat by it, even after a summary.
    if let Some(h) = head.as_object_mut() { h.remove("usage"); }
    head["content"] = json!(content);
    Ok(Item::Assistant { text, reasoning, calls, usage: json!({"prompt_tokens": total, "completion_tokens": n("output_tokens"), "prompt_tokens_details": {"cached_tokens": read}, "cost": cost}), native: json!({"from": "claude", "message": head}) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_history_alternates_and_keeps_what_claude_signed() {
        let call = |n: &str| Call { id: n.into(), model_id: format!("call:{n}"), name: "terminal".into(), arguments: r#"{"command":"x"}"#.into() };
        let assistant = |text: &str, calls: Vec<Call>, native: Value| Item::Assistant { text: text.into(), reasoning: String::new(), calls, usage: Value::Null, native };
        let signed = json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": "s"}, {"type": "text", "text": "done"}]});
        let items = [
            Item::user("a"), Item::user("b"),
            assistant("", vec![call("1"), call("2")], Value::Null),
            Item::ToolResult { call_id: "2".into(), content: "two".into(), pictures: vec!["p".into(), "gone".into()] },
            Item::ToolResult { call_id: "1".into(), content: "one".into(), pictures: vec![] },
            Item::User { text: "c".into(), pictures: vec!["p".into()] },
            assistant("done", vec![], json!({"from": "claude", "message": signed})),
            assistant("", vec![], Value::Null),
            Item::Job { call_id: "3".into(), content: "ended".into() },
        ];
        let f = frames(&items, &HashMap::from([("p".into(), Picture { r#type: "image/png".into(), data: vec![0, 0, 0] })]));
        assert_eq!(f.iter().map(|m| m["role"].as_str().unwrap()).collect::<Vec<_>>(), ["user", "assistant", "user", "assistant", "user"]);
        assert_eq!(f[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!((&f[1]["content"][0]["id"], &f[1]["content"][0]["name"]), (&json!("call_1"), &json!("mcp__hermod__terminal")));
        let r = &f[2]["content"];
        assert_eq!((&r[0]["tool_use_id"], &r[0]["content"][0]["text"], &r[1]["content"][1]["source"]["data"], &r[1]["content"][2]["text"], &r[2]["source"]["data"], &r[3]["text"]),
            (&json!("call_1"), &json!("one"), &json!("AAAA"), &json!("[its picture is left out here]"), &json!("AAAA"), &json!("c")));
        assert_eq!(f[3], signed);
    }

    #[test]
    fn the_head_of_an_answer_tells_what_is_used() {
        let h: HeaderMap = [("anthropic-ratelimit-unified-5h-utilization", "0.25"), ("anthropic-ratelimit-unified-5h-reset", "1798400000")].iter().map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap())).collect();
        assert_eq!(windows(&h), [Window { minutes: 300, used: 0.25, resets: Some(1_798_400_000.0) }]);
    }

    #[test]
    fn the_mark_goes_where_the_next_request_is_the_same() {
        let mark = json!({"type": "ephemeral", "ttl": "1h"});
        let mut first = json!({"messages": [{"role": "user", "content": [text("note"), text("one")]}, {"role": "system", "content": [{"type": "text", "text": "env", "cache_control": mark}]}]});
        let before = first.clone();
        move_mark(&mut first);
        assert_eq!(first, before);
        let mut later = json!({"messages": [{"role": "user", "content": [text("one")]}, {"role": "assistant", "content": [{"type": "tool_use", "id": "a"}, {"type": "thinking", "thinking": ""}]},
            {"role": "user", "content": [text("note"), text("two")]}, {"role": "system", "content": [{"type": "text", "text": "date", "cache_control": mark}]}]});
        move_mark(&mut later);
        assert_eq!((&later["messages"][1]["content"][0]["cache_control"], later["messages"][3]["content"][0].get("cache_control")), (&mark, None));
    }
}
