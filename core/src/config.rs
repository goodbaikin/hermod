//! hermod.yaml, checked as a whole before anything starts.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use crate::{provider::Seen, skills::Shelf, web::Search};
use std::{collections::BTreeMap, path::{Path, PathBuf}};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "listen")]
    pub listen: String,
    pub providers: BTreeMap<String, Provider>,
    pub defaults: Defaults,
    pub profiles: BTreeMap<String, Profile>,
    /// Folders with skills for all profiles, beside those of each.
    #[serde(default)]
    pub skills: Vec<PathBuf>,
    /// Of the user, such as Asia/Tokyo. That of this machine, unless given.
    pub timezone: Option<String>,
    pub memory: Option<Memory>,
    /// Puts what was learned in chats into the memory, once nobody uses them any more.
    pub digest: Option<Digest>,
    #[serde(default)]
    pub search: Search,
    /// The program that reads pages, with what comes before its own arguments.
    #[serde(default = "blood_browser")]
    pub blood_browser: Vec<String>,
    /// Where all this lies.
    #[serde(skip)]
    pub home: PathBuf,
    /// Starts of the core in a row, each soon after the last, that a chat may see without getting anywhere.
    #[serde(default = "max_restarts")]
    pub max_restarts: u32,
}

fn blood_browser() -> Vec<String> {
    vec!["blood-browser".into()]
}

fn claude() -> String {
    "claude".into()
}

fn yes() -> bool {
    true
}

fn max_restarts() -> u32 {
    5
}

fn listen() -> String {
    "0.0.0.0:8643".into()
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Provider {
    /// Any OpenAI-compatible Chat Completions API, OpenRouter included.
    Openai {
        base_url: String, key: Option<String>,
        /// Whether its models take pictures.
        #[serde(default = "yes")]
        pictures: bool,
        /// How many tokens its models can read, if the provider does not tell.
        context: Option<u64>,
    },
    /// A Claude subscription, through the official `claude`, signed in where the core runs.
    ClaudeCode {
        #[serde(default = "claude")]
        command: String,
        /// Where that login is, unless in ~/.claude.
        config_dir: Option<PathBuf>,
        #[serde(skip)]
        work: PathBuf,
        #[serde(skip)]
        seen: Seen,
    },
    /// A ChatGPT subscription; sign in with `hermod-core login codex`.
    Codex(Codex),
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Codex {
    #[serde(default = "codex_url")]
    pub base_url: String,
    #[serde(default = "codex_auth")]
    pub auth_url: String,
    /// The login.
    #[serde(skip)]
    pub file: PathBuf,
    #[serde(skip)]
    pub seen: Seen,
}
pub fn codex_url() -> String { "https://chatgpt.com/backend-api/codex".into() }
pub fn codex_auth() -> String { "https://auth.openai.com".into() }

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    /// `provider/model`
    pub model: String,
    pub effort: Option<String>,
    /// Names chats by what they are about. They keep the start of their first message, unless given.
    pub title_model: Option<String>,
    #[serde(default)]
    pub compression: Compression,
    #[serde(default)]
    pub subagents: Subagents,
    #[serde(default)]
    pub goals: Goals,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Subagents {
    /// Of one chat at the same time.
    pub max_running: u32,
    /// 1: agents cannot start others. 0: there are none.
    pub max_depth: u32,
}
impl Default for Subagents { fn default() -> Self { Subagents { max_running: 4, max_depth: 1 } } }

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Goals {
    /// Judges whether a goal is reached. The model of the summaries, unless given.
    pub model: Option<String>,
    /// Replies until it asks the user.
    pub max_rounds: u32,
}
impl Default for Goals { fn default() -> Self { Goals { model: None, max_rounds: 20 } } }

/// A Hindsight server.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Memory { pub url: String, pub key: Option<String> }

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Digest {
    pub model: String,
    #[serde(default = "idle_hours")]
    pub idle_hours: f64,
    #[serde(default = "daily_budget")]
    pub daily_budget_usd: f64,
}
fn idle_hours() -> f64 { 2.0 }
fn daily_budget() -> f64 { 0.5 }

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Compression {
    /// Writes the summaries. The model of the chat, unless given.
    pub model: Option<String>,
    /// The part of what the model can read at which the start of a chat is summarised.
    pub threshold: f64,
}
impl Default for Compression {
    fn default() -> Self {
        Compression { model: None, threshold: 0.8 }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub node: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Its bank in the memory.
    pub memory_bank: Option<String>,
    /// Folders with skills that only this profile has.
    #[serde(default)]
    pub skills: Vec<PathBuf>,
}

pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

impl Config {
    pub fn load(path: &Path, secrets: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut c: Config = serde_yaml_ng::from_str(&text).with_context(|| format!("in {}", path.display()))?;
        let known: BTreeMap<String, String> = match std::fs::read_to_string(secrets) {
            Ok(t) => serde_yaml_ng::from_str(&t).with_context(|| format!("in {}", secrets.display()))?,
            Err(_) => BTreeMap::new(),
        };
        c.home = path.parent().unwrap_or(Path::new("/")).into();
        let secret = |of: &str, key: &mut Option<String>| -> Result<()> {
            let Some(reference) = key else { return Ok(()) };
            let name = reference.strip_prefix("secret:").with_context(|| format!("{of} must be secret:NAME"))?;
            *key = Some(known.get(name).with_context(|| format!("{of}: no secret named {name}"))?.clone());
            Ok(())
        };
        if let Some(m) = &mut c.memory { secret("memory.key", &mut m.key)? }
        for d in c.skills.iter_mut().chain(c.profiles.values_mut().flat_map(|p| &mut p.skills)) { if let Ok(rest) = d.strip_prefix("~") { *d = std::env::home_dir().unwrap_or_default().join(rest) } }
        if let Some(z) = &c.timezone { crate::when::set_zone(z)? }
        for (name, provider) in &mut c.providers {
            let key = match provider {
                Provider::Openai { key, .. } => key,
                Provider::Codex(x) => { x.file = c.home.join("codex.json"); continue }
                Provider::ClaudeCode { config_dir, work, .. } => {
                    if let Some(d) = config_dir && let Ok(rest) = d.strip_prefix("~") { *d = std::env::home_dir().unwrap_or_default().join(rest) }
                    *work = path.parent().unwrap_or(Path::new("/")).join("claude");
                    continue;
                }
            };
            secret(&format!("providers.{name}.key"), key)?;
        }
        for model in std::iter::once(&c.defaults.model).chain(c.profiles.values().filter_map(|p| p.model.as_ref())).chain(&c.defaults.compression.model).chain(&c.defaults.goals.model).chain(&c.defaults.title_model).chain(c.digest.as_ref().map(|d| &d.model)) {
            c.provider(model)?;
        }
        ensure!(c.profiles.contains_key("default"), "profiles.default is missing");
        for e in c.profiles.values().map(|p| &p.effort).chain([&c.defaults.effort]).flatten() {
            ensure!(EFFORTS.contains(&&**e), "effort is one of {}, not {e}", EFFORTS.join(", "));
        }
        ensure!((0.1..=0.95).contains(&c.defaults.compression.threshold), "defaults.compression.threshold must be from 0.1 to 0.95");
        Ok(c)
    }

    pub fn shelf(&self, profile: &str) -> Shelf {
        let home = self.home.join("profiles").join(profile);
        let of_profile = self.profiles.get(profile).map(|p| p.skills.clone()).unwrap_or_default();
        Shelf { skills: [home.join("skills")].into_iter().chain(of_profile).chain([self.home.join("skills")]).chain(self.skills.clone()).collect(), home }
    }

    /// `openrouter/vendor/model` -> (openrouter, vendor/model)
    pub fn provider<'a>(&'a self, model: &'a str) -> Result<(&'a Provider, &'a str)> {
        let (name, id) = model.split_once('/').with_context(|| format!("model {model} is not provider/model"))?;
        Ok((self.providers.get(name).with_context(|| format!("model {model}: no provider named {name}"))?, id))
    }
}
