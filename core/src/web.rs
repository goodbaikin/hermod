//! Searching the web and reading pages.
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, process::Stdio, sync::Mutex, time::{Duration, Instant}};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// SearXNG or RustXNG.
    Xng,
    /// The result pages of Yahoo! JAPAN and Bing, read with Lightpanda.
    Lightpanda,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Search {
    /// Asked in this order until one has results.
    #[serde(rename = "use")]
    pub sources: Vec<Source>,
    pub xng_url: Option<String>,
    /// Only these engines of it. Its usual ones, if empty.
    pub xng_engines: Vec<String>,
}
impl Default for Search { fn default() -> Self { Search { sources: vec![Source::Xng, Source::Lightpanda], xng_url: None, xng_engines: vec![] } } }

#[derive(Debug, PartialEq)]
pub struct Hit { title: String, url: String, text: String }

/// A page that gave nothing is left alone for so long: it may have had enough of us.
const REST: Duration = Duration::from_secs(600);
const MOST: usize = 10;
/// Characters of a page returned at once.
const SHOWN: usize = 20_000;

const PAGES: [(&str, &str); 2] = [("Yahoo! JAPAN", "https://search.yahoo.co.jp/search"), ("Bing", "https://www.bing.com/search")];

pub struct Web { http: reqwest::Client, search: Search, lightpanda: Vec<String>, resting: Mutex<HashMap<&'static str, Instant>> }

impl Web {
    pub fn new(http: reqwest::Client, search: Search, lightpanda: Vec<String>) -> Self { Web { http, search, lightpanda, resting: Default::default() } }

    /// Results, or why there are none: the model must know whether there is nothing or nobody was asked.
    pub async fn search(&self, query: &str) -> Result<String> {
        ensure!(!query.trim().is_empty(), "web_search needs query");
        let mut failed = vec![];
        for source in &self.search.sources {
            match source {
                Source::Xng => match self.xng(query).await { Ok(hits) if !hits.is_empty() => return Ok(shown(&hits, "")), Ok(_) => failed.push("xng: no results".into()), Err(e) => failed.push(format!("xng: {e:#}")) },
                Source::Lightpanda => for (name, base) in PAGES {
                    if self.resting.lock().unwrap().get(name).is_some_and(|t| t.elapsed() < REST) { failed.push(format!("{name}: gave nothing lately, so it was not asked")); continue }
                    let page = reqwest::Url::parse_with_params(base, [(if base.contains("yahoo") { "p" } else { "q" }, query)])?;
                    match self.fetch(page.as_str(), false).await.map(|p| results(&p.text)) {
                        Ok(hits) if !hits.is_empty() => return Ok(shown(&hits, name)),
                        other => {
                            self.resting.lock().unwrap().insert(name, Instant::now());
                            failed.push(match other { Err(e) => format!("{name}: {e:#}"), _ => format!("{name}: no results could be read; it may ask for a CAPTCHA") });
                        }
                    }
                },
            }
        }
        Ok(format!("[no results; that does not mean there is nothing]\n{}", failed.join("\n")))
    }

    async fn xng(&self, query: &str) -> Result<Vec<Hit>> {
        let base = self.search.xng_url.as_deref().context("search.xng_url is not set")?;
        let mut asked = vec![("q", query.to_string()), ("format", "json".into())];
        if !self.search.xng_engines.is_empty() { asked.push(("engines", self.search.xng_engines.join(","))) }
        let url = reqwest::Url::parse_with_params(&format!("{}/search", base.trim_end_matches('/')), asked)?;
        let v: Value = self.http.get(url).timeout(Duration::from_secs(20)).send().await?.error_for_status()?.json().await.context("no JSON; is the format json turned on there?")?;
        let text = |r: &Value, k: &str| r[k].as_str().unwrap_or_default().to_string();
        let hits: Vec<Hit> = v["results"].as_array().into_iter().flatten().take(MOST).map(|r| Hit { title: text(r, "title"), url: text(r, "url"), text: text(r, "content") }).filter(|h| !h.url.is_empty()).collect();
        let silent: Vec<String> = v["unresponsive_engines"].as_array().into_iter().flatten().map(|e| format!("{} ({})", e[0].as_str().unwrap_or("?"), e[1].as_str().unwrap_or("?"))).collect();
        if hits.is_empty() && !silent.is_empty() { bail!("no engine answered: {}", silent.join(", ")) }
        Ok(hits)
    }

    /// The text of a page, from the character `offset` on.
    pub async fn read(&self, url: &str, offset: usize) -> Result<String> {
        let u = reqwest::Url::parse(url).with_context(|| format!("{url} is not a URL"))?;
        ensure!(matches!(u.scheme(), "http" | "https"), "only http and https can be read");
        let p = self.fetch(u.as_str(), true).await?;
        ensure!(p.text.trim().chars().count() >= 80, "the page has no text to read (HTTP {}): {:?}", p.status, p.text.trim());
        Ok(part(&p.text, offset, if p.status >= 400 { format!("[HTTP {}]\n", p.status) } else { String::new() }))
    }

    async fn fetch(&self, url: &str, only_content: bool) -> Result<Page> {
        let (program, first) = self.lightpanda.split_first().context("lightpanda is empty in hermod.yaml")?;
        let mut c = tokio::process::Command::new(program);
        c.args(first).args(["fetch", "--json", "--dump", "markdown", "--strip-mode", "invisible"]);
        if only_content { c.args(["--strip-mode", "shell"]); }
        let ran = c.arg(url).stdin(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true).output();
        let out = tokio::time::timeout(Duration::from_secs(45), ran).await.context("the page took too long")?.with_context(|| format!("cannot start {program}, which reads pages; see lightpanda in hermod.yaml"))?;
        let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else { bail!("lightpanda failed: {}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or_default()) };
        if let Some(e) = v["error"].as_str() { bail!("the page did not load: {e}") }
        if let Some(b) = v["bot_challenge"].as_str() { bail!("the site wants proof that a person is there ({b})") }
        Ok(Page { status: v["http_status"].as_u64().unwrap_or(0), text: v["content"].as_str().unwrap_or_default().into() })
    }
}

struct Page { status: u64, text: String }

pub fn part(text: &str, offset: usize, before: String) -> String {
    let all = text.chars().count();
    let some: String = text.chars().skip(offset).take(SHOWN).collect();
    let end = (offset + SHOWN).min(all);
    if some.is_empty() { return format!("{before}[the page has only {all} characters]") }
    if end < all { format!("{before}{some}\n[{end} of {all} characters; read on with offset {end}]") } else { before + &some }
}

fn shown(hits: &[Hit], from: &str) -> String {
    let list: String = hits.iter().enumerate().map(|(n, h)| format!("{}. {}\n   {}\n{}", n + 1, h.title, h.url, if h.text.is_empty() { String::new() } else { format!("   {}\n", h.text) })).collect();
    if from.is_empty() { list } else { format!("{list}[from {from}]") }
}

/// `[title](url)` at the start of a line, however many brackets the title has.
fn link(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('[')?;
    let at = rest.find("](")?;
    Some((&rest[..at], rest[at + 2..].split_once(')')?.0))
}

/// Bing hides where a link goes.
fn uncovered(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    if !u.host_str()?.ends_with("bing.com") { return Some(url.into()) }
    let hidden = u.query_pairs().find(|(k, _)| k == "u")?.1;
    let real = String::from_utf8(base64::prelude::BASE64_URL_SAFE_NO_PAD.decode(hidden.strip_prefix("a1")?.trim_end_matches('=')).ok()?).ok()?;
    real.starts_with("http").then_some(real)
}

/// The results on a page of Yahoo! JAPAN or Bing as Markdown: a numbered link or one in a heading, and what is said below.
fn results(page: &str) -> Vec<Hit> {
    let plain = |s: &str| s.replace("**", "").replace('\\', "");
    let mut hits: Vec<Hit> = vec![];
    let mut open = false;
    for line in page.lines().map(str::trim) {
        let numbered = line.split_once(". ").filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).map(|(_, r)| r.trim());
        if let Some((title, url)) = numbered.or(line.strip_prefix("## ")).and_then(link) {
            open = false;
            let Some(url) = uncovered(url).filter(|u| !u.contains("://search.yahoo.co.jp/") && !hits.iter().any(|h| h.url == *u)) else { continue };
            hits.push(Hit { title: plain(title), url, text: String::new() });
            open = true;
        } else if line.starts_with(['#', '[']) || line.starts_with("*http") || numbered.is_some() || line.ends_with(". ") {
            open = false;
        } else if open && !line.is_empty() && line.parse::<u32>().is_err() {
            let t = plain(line.split("[Read more]").next().unwrap_or_default());
            let last = &mut hits.last_mut().unwrap().text;
            if last.chars().count() < 400 { if !last.is_empty() { last.push(' ') } *last += t.trim(); }
        }
    }
    hits.truncate(MOST);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_are_read_from_pages_as_they_were_in_december_2026() {
        let yahoo = results(include_str!("../tests/pages/yahoo.md"));
        assert_eq!(yahoo.len(), 10, "{yahoo:#?}");
        assert_eq!((&*yahoo[0].title, &*yahoo[0].url), ("select in tokio - Rust - Docs.rs", "https://docs.rs/tokio/latest/tokio/macro.select.html"));
        assert!(yahoo[0].text.starts_with("The select! macro is a powerful tool") && yahoo.iter().all(|h| !h.text.contains("http")), "{yahoo:#?}");
        let bing = results(include_str!("../tests/pages/bing.md"));
        assert!(bing.len() >= 8, "{bing:#?}");
        assert!(bing.iter().all(|h| h.url.starts_with("http") && !h.url.contains("bing.com") && !h.title.is_empty() && !h.text.contains("Read more")), "{bing:#?}");
        assert!(results("## [Sign in](https://www.bing.com/x)\nPlease solve the challenge").is_empty());
    }

    #[test]
    fn a_long_page_is_read_in_parts() {
        let page = "あ".repeat(SHOWN + 5);
        assert!(part(&page, 0, String::new()).ends_with("\n[20000 of 20005 characters; read on with offset 20000]"));
        assert_eq!(part(&page, SHOWN, "x".into()), "xあああああ");
        assert!(part("abc", 9, String::new()).contains("only 3"));
    }
}
