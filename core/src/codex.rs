//! Models of a ChatGPT subscription, over the API that Codex uses. That API is not a public one and may change.
//! The login is Hermod's own: renewing it makes the old one void, so it cannot be shared with another program.
use crate::{config::Codex, nodes::pb::Picture, provider::{Delta, Events, Failure, Window, says_too_long, see}, store::{Call, Item}};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, time::Duration};

/// Of the Codex programs, which the login page knows.
const CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CONTEXT: u64 = 272_000;
const PATIENCE: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct Login { access_token: String, refresh_token: String }

/// One renewal at a time: a second one with the same token would end the login.
static RENEWING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Login {
    fn load(file: &Path) -> Result<Self> { serde_json::from_slice(&std::fs::read(file).context("not signed in to ChatGPT; run `hermod-core login codex`")?).context("codex.json is damaged; run `hermod-core login codex`") }

    /// Readable by the user alone, and never half written.
    fn save(&self, file: &Path) -> Result<()> {
        let mut new = tempfile::NamedTempFile::new_in(file.parent().context("no folder")?)?;
        serde_json::to_writer(&mut new, self)?;
        new.as_file().sync_all()?;
        new.persist(file)?;
        Ok(())
    }

    /// What the token says about itself. Nothing is decided by it, so it is not checked.
    fn claims(&self) -> Value {
        self.access_token.split('.').nth(1).and_then(|p| base64::prelude::BASE64_URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn fresh(&self) -> bool { self.claims()["exp"].as_f64().is_none_or(|e| e > crate::when::now() + 300.0) }

    fn sign(&self, r: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let about = &self.claims()["https://api.openai.com/auth"];
        let mut r = r.bearer_auth(&self.access_token).header("originator", "hermod").header("user-agent", concat!("Hermod/", env!("CARGO_PKG_VERSION")));
        if let Some(a) = about["chatgpt_account_id"].as_str() { r = r.header("ChatGPT-Account-ID", a) }
        if let Some(a) = about["chatgpt_data_residency"].as_str().or(about["chatgpt_compute_residency"].as_str()) { r = r.header("x-openai-internal-codex-residency", a) }
        r
    }
}

/// The login, renewed when it is about to end, or when `refused` is the token that no longer works.
async fn login(http: &reqwest::Client, c: &Codex, refused: Option<&str>) -> Result<Login> {
    let good = |l: &Login| l.fresh() && refused != Some(&*l.access_token);
    let now = Login::load(&c.file)?;
    if good(&now) { return Ok(now) }
    let _one = RENEWING.lock().await;
    let now = Login::load(&c.file)?;
    if good(&now) { return Ok(now) }
    let form = [("grant_type", "refresh_token"), ("refresh_token", &*now.refresh_token), ("client_id", CLIENT)];
    let r = http.post(format!("{}/oauth/token", c.auth_url)).form(&form).timeout(PATIENCE).send().await.context("cannot reach the login of OpenAI")?;
    let (status, v) = (r.status(), r.json::<Value>().await.unwrap_or_default());
    ensure!(status != 400 && status != 401 && status != 403, "the ChatGPT login has ended; run `hermod-core login codex`");
    let access = v["access_token"].as_str().with_context(|| format!("the login could not be renewed (HTTP {status})"))?;
    let new = Login { access_token: access.into(), refresh_token: v["refresh_token"].as_str().unwrap_or(&now.refresh_token).into() };
    new.save(&c.file)?;
    Ok(new)
}

/// Sign in with a code that the user types into a page, on any machine.
pub async fn sign_in(c: &Codex) -> Result<()> {
    let http = reqwest::Client::new();
    let start: Value = http.post(format!("{}/api/accounts/deviceauth/usercode", c.auth_url)).json(&json!({"client_id": CLIENT})).timeout(PATIENCE).send().await?.error_for_status()?.json().await?;
    let (code, device) = (start["user_code"].as_str().context("no code came")?, start["device_auth_id"].as_str().context("no code came")?);
    println!("Open {}/codex/device and enter this code within 15 minutes:\n\n  {code}\n", c.auth_url);
    let every = start["interval"].as_u64().or(start["interval"].as_str().and_then(|i| i.parse().ok())).unwrap_or(5).max(if c.auth_url == crate::config::codex_auth() { 3 } else { 0 });
    let until = tokio::time::Instant::now() + Duration::from_secs(900);
    let given: Value = loop {
        ensure!(tokio::time::Instant::now() < until, "nobody entered the code in time");
        tokio::time::sleep(Duration::from_secs(every)).await;
        let Ok(r) = http.post(format!("{}/api/accounts/deviceauth/token", c.auth_url)).json(&json!({"device_auth_id": device, "user_code": code})).timeout(PATIENCE).send().await else { continue };
        match r.status().as_u16() { 200 => break r.json().await?, 403 | 404 | 429 | 500.. => {} s => bail!("the login was refused (HTTP {s})") } // not entered yet
    };
    let part = |k: &str| given[k].as_str().context("the login gave no code");
    let back = format!("{}/deviceauth/callback", c.auth_url);
    let form = [("grant_type", "authorization_code"), ("code", part("authorization_code")?), ("redirect_uri", &*back), ("client_id", CLIENT), ("code_verifier", part("code_verifier")?)];
    let login: Login = http.post(format!("{}/oauth/token", c.auth_url)).form(&form).timeout(PATIENCE).send().await?.error_for_status()?.json().await.context("the login gave no tokens")?;
    login.save(&c.file)?;
    println!("Signed in.");
    Ok(())
}

pub async fn models(http: &reqwest::Client, c: &Codex) -> Result<Vec<Value>> {
    let r = login(http, c, None).await?.sign(http.get(format!("{}/models?client_version=99.0.0", c.base_url))).timeout(PATIENCE).send().await?;
    let v: Value = r.error_for_status()?.json().await?;
    Ok(v["models"].as_array().into_iter().flatten().map(|m| json!({"id": m["slug"], "context": m["context_window"]})).collect())
}

pub async fn context(http: &reqwest::Client, c: &Codex, model: &str) -> u64 { models(http, c).await.ok().and_then(|all| all.iter().find(|m| m["id"] == model)?["context"].as_u64()).unwrap_or(CONTEXT) }

fn shown(p: Option<&Picture>) -> Value {
    p.map_or_else(|| json!({"type": "input_text", "text": crate::provider::LEFT_OUT}), |p| json!({"type": "input_image", "image_url": format!("data:{};base64,{}", p.r#type, base64::prelude::BASE64_STANDARD.encode(&p.data))}))
}

/// The windows of the plan, from the head of an answer.
fn windows(h: &reqwest::header::HeaderMap) -> Vec<Window> {
    let n = |k: String| h.get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<f64>().ok());
    ["primary", "secondary"].into_iter().filter_map(|w| Some(Window { minutes: n(format!("x-codex-{w}-window-minutes"))? as u64, used: n(format!("x-codex-{w}-used-percent"))? / 100.0, resets: n(format!("x-codex-{w}-reset-at")) })).collect()
}

/// The history as the items of this API. `signed`: with the thoughts that only the API itself can read.
fn input(items: &[Item], pictures: &HashMap<String, Picture>, signed: bool) -> Vec<Value> {
    let results: HashMap<&str, (&str, &Vec<String>)> = items.iter().filter_map(|i| match i { Item::ToolResult { call_id, content, pictures } => Some((&**call_id, (&**content, pictures))), _ => None }).collect();
    let user = |t: &str| json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": t}]});
    let mut out = vec![];
    for item in items {
        match item {
            Item::User { text, pictures: with } if with.is_empty() => out.push(user(text)),
            Item::User { text, pictures: with } => out.push(json!({"type": "message", "role": "user", "content": with.iter().map(|p| shown(pictures.get(p))).chain((!text.is_empty()).then(|| json!({"type": "input_text", "text": text}))).collect::<Vec<_>>()})),
            Item::Assistant { text, calls, native, .. } => {
                if native["from"] == "codex" { out.extend(native["output"].as_array().into_iter().flatten().filter(|i| signed || i["type"] != "reasoning").cloned()) } else {
                    if !text.trim().is_empty() { out.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})) }
                    out.extend(calls.iter().map(|c| json!({"type": "function_call", "call_id": c.model_id, "name": c.name, "arguments": c.arguments})));
                }
                for c in calls {
                    let (content, with) = results.get(&*c.id).copied().map_or(("[no result]", &[][..]), |(t, p)| (t, p));
                    let output = if with.is_empty() { json!(content) } else {
                        [json!({"type": "input_text", "text": content})].into_iter().chain(with.iter().map(|p| shown(pictures.get(p)))).collect()
                    };
                    out.push(json!({"type": "function_call_output", "call_id": c.model_id, "output": output}));
                }
            }
            Item::ToolResult { .. } | Item::Notice { .. } | Item::Summary { .. } => {}
            told => if let Some(t) = told.told() { out.push(user(&t)) }
        }
    }
    out
}

pub async fn reply(http: &reqwest::Client, c: &Codex, model: &str, effort: Option<&str>, system: &str, items: &[Item], pictures: &HashMap<String, Picture>, tools: &[Value], delta: impl Fn(Delta)) -> Result<Item, Failure> {
    let fatal = |e: anyhow::Error| Failure::new(format!("{e:#}"), false);
    let first = items.first().map(|i| json!(i).to_string()).unwrap_or_default();
    let cache: String = Sha256::digest(format!("{system}\0{first}")).iter().take(16).map(|b| format!("{b:02x}")).collect();
    let mut body = json!({"model": model, "instructions": system, "store": false, "stream": true, "include": ["reasoning.encrypted_content"], "reasoning": {"summary": "auto"}, "prompt_cache_key": cache});
    if let Some(e) = effort { body["reasoning"]["effort"] = json!(e) }
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(|t| &t["function"]).map(|f| json!({"type": "function", "name": f["name"], "description": f["description"], "parameters": f["parameters"], "strict": false})).collect();
        (body["tool_choice"], body["parallel_tool_calls"]) = (json!("auto"), json!(true));
    }
    let mut who = login(http, c, None).await.map_err(fatal)?;
    let (mut signed, mut renewed) = (true, false);
    let response = loop {
        body["input"] = json!(input(items, pictures, signed));
        let ask = who.sign(http.post(format!("{}/responses", c.base_url))).header("session_id", &cache).json(&body).send();
        let r = tokio::time::timeout(Duration::from_secs(300), ask).await.map_err(|_| Failure::new("no answer from the model", true))?.map_err(|e| Failure::new(e, true))?;
        let status = r.status();
        see(&c.seen, windows(r.headers()));
        if status.is_success() { break r }
        if status == 401 && !renewed { (who, renewed) = (login(http, c, Some(&who.access_token)).await.map_err(fatal)?, true); continue }
        let text = r.text().await.unwrap_or_default();
        // Thoughts from another account or an older model cannot be read any more. The rest still can.
        if signed && text.contains("encrypted_content") { signed = false; continue }
        return Err(refused(status.as_u16(), &text));
    };

    let mut events = Events::new(response);
    let (mut output, mut usage, mut ended) = (vec![], Value::Null, None);
    while let Some(mut v) = events.next().await? {
        let kind = v["type"].as_str().unwrap_or_default().to_string();
        match &*kind {
            "response.output_text.delta" => delta(Delta::Text(v["delta"].as_str().unwrap_or_default().into())),
            "response.reasoning_summary_text.delta" => delta(Delta::Reasoning(v["delta"].as_str().unwrap_or_default().into())),
            "response.output_item.done" => {
                let mut item = v["item"].take();
                // Nothing is stored there, so there is nothing these would name.
                if let Some(o) = item.as_object_mut() { o.remove("id"); o.remove("status"); }
                output.push(item);
            }
            "response.completed" | "response.incomplete" => { usage = v["response"]["usage"].take(); ended = Some((kind == "response.completed", v["response"]["incomplete_details"]["reason"].as_str().unwrap_or("unknown").to_string())); break }
            "response.failed" | "error" => {
                let e = if v["response"]["error"].is_null() { if v["error"].is_null() { &v } else { &v["error"] } } else { &v["response"]["error"] };
                return Err(refused(500, &json!({"error": e}).to_string()));
            }
            _ => {}
        }
    }
    let Some((whole, why)) = ended else { return Err(Failure::new("the reply was cut off", true)) };
    let calls: Vec<Call> = output.iter().filter(|i| i["type"] == "function_call").map(|i| {
        let s = |k: &str| i[k].as_str().unwrap_or_default().to_string();
        Call { id: uuid::Uuid::new_v4().to_string(), model_id: s("call_id"), name: s("name"), arguments: s("arguments") }
    }).collect();
    let texts = |kind: &str, list: &str| output.iter().filter(|i| i["type"] == kind).flat_map(|i| i[list].as_array().into_iter().flatten()).filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n\n");
    let (text, reasoning) = (texts("message", "content"), texts("reasoning", "summary"));
    if !whole && !calls.is_empty() { return Err(Failure::new(format!("the reply ended inside a tool call: {why}"), false)) }
    if text.is_empty() && calls.is_empty() { return Err(Failure::new(if whole { "the model said nothing".into() } else { format!("the reply ended early: {why}") }, whole)) }
    let usage = json!({"prompt_tokens": usage["input_tokens"], "completion_tokens": usage["output_tokens"], "prompt_tokens_details": {"cached_tokens": usage["input_tokens_details"]["cached_tokens"]}});
    Ok(Item::Assistant { text, reasoning, calls, usage, native: json!({"from": "codex", "output": output}) })
}

fn refused(status: u16, text: &str) -> Failure {
    let v: Value = serde_json::from_str(text).unwrap_or_default();
    let e = &v["error"];
    let kind = e["type"].as_str().or(e["code"].as_str()).unwrap_or_default();
    if kind == "usage_limit_reached" || e["code"] == "usage_limit_reached" {
        let until = e["resets_at"].as_f64().or(e["resets_in_seconds"].as_f64().map(|s| crate::when::now() + s)).map_or(String::new(), |t| format!("; it is free again at {}", crate::when::clock(t)));
        return Failure::new(format!("the limit of the ChatGPT plan is reached{until}"), false);
    }
    let said = e["message"].as_str().or(v["detail"].as_str()).map_or_else(|| text.chars().take(500).collect(), String::from);
    let retry = !["invalid_prompt", "invalid_request_error", "insufficient_quota"].contains(&kind) && (status >= 500 || status == 429 || status == 408);
    Failure { too_long: says_too_long(text), ..Failure::new(format!("ChatGPT (HTTP {status}): {said}"), retry) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_from_another_model_and_one_of_its_own() {
        let call = |n: &str| Call { id: n.into(), model_id: format!("m{n}"), name: "terminal".into(), arguments: "{}".into() };
        let own = json!([{"type": "reasoning", "encrypted_content": "x", "summary": []}, {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}]);
        let items = [
            Item::user("a"),
            Item::Assistant { text: "t".into(), reasoning: "r".into(), calls: vec![call("1"), call("2")], usage: Value::Null, native: json!({"from": "claude"}) },
            Item::ToolResult { call_id: "2".into(), content: "two".into(), pictures: vec!["p".into(), "gone".into()] },
            Item::ToolResult { call_id: "1".into(), content: "one".into(), pictures: vec![] },
            Item::Assistant { text: "ok".into(), reasoning: String::new(), calls: vec![], usage: Value::Null, native: json!({"from": "codex", "output": own}) },
        ];
        let i = input(&items, &HashMap::from([("p".into(), Picture { r#type: "image/png".into(), data: vec![0, 0, 0] })]), true);
        assert_eq!(i.iter().map(|i| i["type"].as_str().unwrap()).collect::<Vec<_>>(), ["message", "message", "function_call", "function_call", "function_call_output", "function_call_output", "reasoning", "message"]);
        assert_eq!((&i[4]["output"], &i[5]["output"][1]["image_url"], &i[5]["output"][2]["type"]), (&json!("one"), &json!("data:image/png;base64,AAAA"), &json!("input_text")));
        assert_eq!(input(&items, &HashMap::new(), false).len(), 7);
    }

    #[test]
    fn a_reached_limit_is_not_tried_again() {
        let f = refused(429, r#"{"error": {"type": "usage_limit_reached", "resets_at": 1798400000}}"#);
        assert!(!f.retry && f.message.contains("free again at 2026-12-27"), "{}", f.message);
        assert!(refused(503, "busy").retry && refused(400, r#"{"detail": "maximum context length"}"#).too_long);
    }
}
