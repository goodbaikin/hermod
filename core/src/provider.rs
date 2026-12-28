//! One streamed model reply from an OpenAI-compatible API.
use crate::{claude, codex, config::Provider, nodes::pb::Picture, store::{Call, Item}};
use base64::Engine;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};

/// Longest silence before a stream counts as dead.
const SILENCE: Duration = Duration::from_secs(300);

pub struct Failure { pub message: String, pub retry: bool, pub too_long: bool }
impl Failure {
    pub fn new(message: impl ToString, retry: bool) -> Self { Failure { message: message.to_string(), retry, too_long: false } }
}

/// The events of a streamed reply, up to its end.
pub struct Events { stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>, buffer: Vec<u8> }

impl Events {
    pub fn new(r: reqwest::Response) -> Self { Events { stream: Box::pin(r.bytes_stream()), buffer: vec![] } }

    pub async fn next(&mut self) -> Result<Option<Value>, Failure> {
        loop {
            while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let Some(data) = line.strip_prefix(b"data:").map(|d| d.trim_ascii()) else { continue };
                if data == b"[DONE]" { return Ok(None) }
                return serde_json::from_slice(data).map(Some).map_err(|e| Failure::new(format!("unreadable reply: {e}"), true));
            }
            match tokio::time::timeout(SILENCE, self.stream.next()).await {
                Err(_) => return Err(Failure::new("the model stopped sending", true)),
                Ok(None) => return Ok(None),
                Ok(Some(c)) => self.buffer.extend_from_slice(&c.map_err(|e| Failure::new(e, true))?),
            }
        }
    }
}

/// Whether an API refuses a request for its length. Each says it in its own words.
pub fn says_too_long(text: &str) -> bool { let t = text.to_lowercase(); ["context length", "context_length", "context window", "maximum context", "too long", "too many tokens"].iter().any(|s| t.contains(s)) }

pub enum Delta { Text(String), Reasoning(String) }

/// Pictures are sent again with every request, so only the last ones are. They leave in groups of four, not one by
/// one: each time the start of the request changes, the provider reads all of it anew.
pub fn pictures(provider: &Provider, items: &[Item]) -> Vec<String> {
    if let Provider::Openai { pictures: false, .. } = provider { return vec![] }
    let all: Vec<&String> = items.iter().filter_map(|i| match i { Item::User { pictures, .. } | Item::ToolResult { pictures, .. } => Some(pictures), _ => None }).flatten().collect();
    all[all.len().saturating_sub(5) / 4 * 4..].iter().map(|p| p.to_string()).collect()
}

/// How many tokens a model can read, from the provider's list: OpenRouter, vLLM and llama.cpp each have a name for it.
pub async fn context(http: &reqwest::Client, provider: &Provider, model: &str) -> Option<u64> {
    let (base_url, key) = match provider {
        Provider::Openai { base_url, key, .. } => (base_url, key),
        Provider::ClaudeCode { .. } => return Some(claude::context(model)),
        Provider::Codex(c) => return Some(codex::context(http, c, model).await),
    };
    let mut request = http.get(format!("{}/models", base_url.trim_end_matches('/'))).timeout(Duration::from_secs(20));
    if let Some(k) = key { request = request.bearer_auth(k) }
    let all: Value = request.send().await.ok()?.json().await.ok()?;
    let m = all["data"].as_array()?.iter().find(|m| m["id"] == model)?;
    m["context_length"].as_u64().or(m["max_model_len"].as_u64()).or(m["meta"]["n_ctx"].as_u64()).or(m["meta"]["n_ctx_train"].as_u64())
}

/// In the place of a picture that is no longer sent.
pub const LEFT_OUT: &str = "[its picture is left out here]";

fn image(p: &Picture) -> Value { json!({"type": "image_url", "image_url": {"url": format!("data:{};base64,{}", p.r#type, base64::prelude::BASE64_STANDARD.encode(&p.data))}}) }

/// The models of a provider: their names, and how much they read if that is known.
pub async fn models(http: &reqwest::Client, provider: &Provider) -> anyhow::Result<Vec<Value>> {
    let (base_url, key, named) = match provider {
        Provider::Openai { base_url, key, models, .. } => (base_url, key, models),
        // It has no list, but names that always mean the latest.
        Provider::ClaudeCode { .. } => return Ok(["opus[1m]", "opus", "sonnet[1m]", "sonnet", "haiku"].iter().map(|m| json!({"id": m, "context": claude::context(m)})).collect()),
        Provider::Codex(c) => return codex::models(http, c).await,
    };
    let mut request = http.get(format!("{}/models", base_url.trim_end_matches('/'))).timeout(Duration::from_secs(20));
    if let Some(k) = key { request = request.bearer_auth(k) }
    let all = async { request.send().await?.error_for_status()?.json::<Value>().await }.await;
    // Those named in the settings can be chosen even while the server is off.
    let all = match all { Err(_) if !named.is_empty() => Value::Null, all => all? };
    let mut found: Vec<Value> = all["data"].as_array().into_iter().flatten().map(|m| json!({"id": m["id"], "context": m["context_length"].as_u64().or(m["max_model_len"].as_u64()).or(m["meta"]["n_ctx"].as_u64())})).collect();
    for m in named { if found.iter().all(|f| f["id"] != **m) { found.push(json!({"id": m, "context": null})) } }
    Ok(found)
}

/// How much of a plan is used up, as its last reply said.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Limits { pub at: f64, pub windows: Vec<Window> }
/// `used` goes from 0 to 1. `minutes` is how long the window is.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Window { pub minutes: u64, pub used: f64, pub resets: Option<f64> }
pub type Seen = std::sync::Arc<std::sync::Mutex<Option<Limits>>>;

pub fn see(seen: &Seen, windows: Vec<Window>) { if !windows.is_empty() { *seen.lock().unwrap() = Some(Limits { at: crate::when::now(), windows }) } }

fn messages(system: &str, items: &[Item], pictures: &HashMap<String, Picture>) -> Vec<Value> {
    let mut out = vec![json!({"role": "system", "content": system})];
    let results: HashMap<&str, (&str, &Vec<String>)> = items.iter().filter_map(|i| match i { Item::ToolResult { call_id, content, pictures } => Some((&**call_id, (&**content, pictures))), _ => None }).collect();
    for item in items {
        match item {
            Item::User { text, pictures: with } if with.is_empty() => out.push(json!({"role": "user", "content": text})),
            Item::User { text, pictures: with } => {
                let shown = with.iter().map(|p| pictures.get(p).map_or_else(|| json!({"type": "text", "text": LEFT_OUT}), image));
                out.push(json!({"role": "user", "content": shown.chain((!text.is_empty()).then(|| json!({"type": "text", "text": text}))).collect::<Vec<_>>()}));
            }
            Item::Assistant { text, calls, .. } => {
                let mut m = json!({"role": "assistant", "content": text});
                if !calls.is_empty() {
                    m["tool_calls"] = calls.iter().map(|c| json!({"id": c.model_id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}})).collect();
                }
                out.push(m);
                // In the order of the calls, whatever order they finished in: the request must not depend on timing.
                let mut shown = vec![];
                for c in calls {
                    let (content, with) = results.get(&*c.id).copied().map_or(("[no result]", &[][..]), |(t, p)| (t, p));
                    let here: Vec<&Picture> = with.iter().filter_map(|p| pictures.get(p)).collect();
                    let note = if with.is_empty() { "" } else if here.is_empty() { "\n[its picture is left out here]" } else { "\n[its picture follows]" };
                    out.push(json!({"role": "tool", "tool_call_id": c.model_id, "content": format!("{content}{note}")}));
                    for p in here {
                        shown.push(json!({"type": "text", "text": format!("The picture from {} ({}):", c.name, c.model_id)}));
                        shown.push(image(p));
                    }
                }
                // Tool results are text only in this API, so the pictures come as if the user had sent them.
                if !shown.is_empty() { out.push(json!({"role": "user", "content": shown})) }
            }
            Item::ToolResult { .. } | Item::Notice { .. } | Item::Summary { .. } => {}
            told => if let Some(t) = told.told() { out.push(json!({"role": "user", "content": t})) }
        }
    }
    out
}

pub async fn reply(http: &reqwest::Client, provider: &Provider, model: &str, effort: Option<&str>, system: &str, items: &[Item], pictures: &HashMap<String, Picture>, tools: &[Value], delta: impl Fn(Delta)) -> Result<Item, Failure> {
    let (base_url, key) = match provider {
        Provider::Openai { base_url, key, .. } => (base_url, key),
        Provider::ClaudeCode { command, config_dir, work, seen } => return claude::reply(http, claude::Claude { command, config_dir: config_dir.as_deref(), work, seen }, model, effort, system, items, pictures, tools, delta).await,
        Provider::Codex(c) => return codex::reply(http, c, model, effort, system, items, pictures, tools, delta).await,
    };
    let mut body = json!({"model": model, "messages": messages(system, items, pictures), "stream": true, "stream_options": {"include_usage": true}});
    if !tools.is_empty() { body["tools"] = json!(tools) }
    if let Some(e) = effort { if base_url.contains("openrouter.ai") { body["reasoning"] = json!({"effort": e}) } else { body["reasoning_effort"] = json!(e) } }
    // Claude reads again from its cache only when asked to.
    if base_url.contains("openrouter.ai") && model.starts_with("anthropic/") { body["cache_control"] = json!({"type": "ephemeral"}) }
    let mut request = http.post(format!("{}/chat/completions", base_url.trim_end_matches('/'))).json(&body);
    if let Some(k) = key { request = request.bearer_auth(k) }
    let response = tokio::time::timeout(SILENCE, request.send()).await.map_err(|_| Failure::new("no answer from the model", true))?.map_err(|e| Failure::new(e, true))?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let too_long = status.is_client_error() && says_too_long(&text);
        return Err(Failure { too_long, ..Failure::new(format!("HTTP {status}: {}", &text[..text.floor_char_boundary(500)]), status.is_server_error() || [408, 429].contains(&status.as_u16())) });
    }

    let mut events = Events::new(response);
    let (mut text, mut reasoning, mut usage, mut finish) = (String::new(), String::new(), Value::Null, None);
    let mut calls: Vec<Call> = vec![];
    while let Some(v) = events.next().await? {
        if !v["error"].is_null() { return Err(Failure::new(&v["error"], true)) }
        if !v["usage"].is_null() { usage = v["usage"].clone() }
        let choice = &v["choices"][0];
        if let Some(f) = choice["finish_reason"].as_str() { finish = Some(f.to_string()) }
        let d = &choice["delta"];
        if let Some(t) = d["content"].as_str().filter(|t| !t.is_empty()) { text += t; delta(Delta::Text(t.into())) }
        if let Some(t) = d["reasoning"].as_str().or(d["reasoning_content"].as_str()).filter(|t| !t.is_empty()) { reasoning += t; delta(Delta::Reasoning(t.into())) }
        for c in d["tool_calls"].as_array().into_iter().flatten() {
            let n = c["index"].as_u64().unwrap_or(0) as usize;
            if n > 255 { return Err(Failure::new("too many tool calls", false)) }
            while calls.len() <= n {
                let id = uuid::Uuid::new_v4().to_string();
                calls.push(Call { model_id: format!("call_{}", &id[..8]), id, name: String::new(), arguments: String::new() });
            }
            if let Some(id) = c["id"].as_str().filter(|i| !i.is_empty()) { calls[n].model_id = id.into() }
            if let Some(name) = c["function"]["name"].as_str() { calls[n].name += name }
            if let Some(a) = c["function"]["arguments"].as_str() { calls[n].arguments += a }
        }
    }
    match finish.as_deref() {
        None => Err(Failure::new("the reply was cut off", true)),
        // A call cut at the limit must not run with half its arguments.
        Some("length") if !calls.is_empty() => Err(Failure::new("the reply reached the output limit inside a tool call", false)),
        _ if text.is_empty() && calls.is_empty() => Err(Failure::new("the model returned nothing", true)),
        _ => Ok(Item::Assistant { text, reasoning, calls, usage, native: Value::Null }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_pictures_follow_the_results_and_leave_in_groups() {
        let provider = |pictures| Provider::Openai { base_url: String::new(), key: None, pictures, context: None, models: vec![] };
        let mut items = vec![];
        for n in 0..12 {
            let sent = pictures(&provider(true), &items);
            assert_eq!(sent.first().map(|s| &**s), [None, Some("p0"), Some("p0"), Some("p0"), Some("p0"), Some("p0"), Some("p0"), Some("p0"), Some("p0"), Some("p4"), Some("p4"), Some("p4")][n], "{n}");
            assert_eq!(sent.len(), n - if n > 8 { 4 } else { 0 });
            let call = Call { id: format!("c{n}"), model_id: format!("m{n}"), name: "desktop".into(), arguments: "{}".into() };
            items.push(Item::Assistant { text: String::new(), reasoning: String::new(), calls: vec![call], usage: Value::Null, native: Value::Null });
            items.push(Item::ToolResult { call_id: format!("c{n}"), content: "seen".into(), pictures: vec![format!("p{n}")] });
        }
        assert!(pictures(&provider(false), &items).is_empty());
        let known = HashMap::from([("p1".to_string(), Picture { r#type: "image/png".into(), data: vec![0, 0, 0] })]);
        let m = messages("s", &items[..4], &known);
        assert_eq!(m.iter().map(|m| m["role"].as_str().unwrap()).collect::<Vec<_>>(), ["system", "assistant", "tool", "assistant", "tool", "user"]);
        assert_eq!(m[2]["content"], "seen\n[its picture is left out here]");
        assert_eq!(m[5]["content"][1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[tokio::test]
    async fn named_models_can_be_chosen_while_their_server_is_off() {
        let off = |models| Provider::Openai { base_url: "http://127.0.0.1:9/v1".into(), key: None, pictures: true, context: None, models };
        let http = reqwest::Client::new();
        assert_eq!(models(&http, &off(vec!["a".into()])).await.unwrap(), [json!({"id": "a", "context": null})]);
        assert!(models(&http, &off(vec![])).await.is_err());
    }
}
