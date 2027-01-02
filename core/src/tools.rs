//! What the model can call, and how each call reaches a node.
use crate::nodes::{Output, pb::{Browser, Changed, Click, Desktop, Done, Empty, Exec, Found, Patch, ReadFile, RunRequest, Screen, Scroll, Search, Seen, Status, Tab, Type, Window, WriteFile, browser::Action, desktop::Action as Do, done::Result as Outcome, run_request::Op}};
use crate::{config::Config, store::{Kind, Session}};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

const TIMEOUT_S: u64 = 600;
const MAX_RESULT: usize = 100_000;
const MAX_PROBLEMS: usize = 20;

/// The tools of a chat. They stay the same as long as it lives, or the provider would read everything anew.
pub fn definitions(s: &Session, c: &Config) -> Vec<Value> {
    let chat = s.kind == Kind::Chat;
    let bank = c.memory.is_some() && c.profiles.get(&s.profile_id).is_some_and(|p| p.memory_bank.is_some());
    all().into_iter().filter(|t| {
        let name = t["function"]["name"].as_str().unwrap_or_default();
        (match name {
            "clarify" | "schedule" => chat,
            "recall" | "retain" | "reflect" => bank,
            "agent_spawn" | "agent_list" | "agent_stop" => s.depth < c.defaults.subagents.max_depth,
            "agent_send" => s.parent.is_some() || s.depth < c.defaults.subagents.max_depth,
            _ => true,
        }) && s.tools.as_ref().is_none_or(|t| t.iter().any(|t| t == name))
    }).collect()
}

/// The tools an agent is limited to, by our names. A wrong name would leave it without the tool, and nobody told.
pub fn only(names: &[Value]) -> Result<Vec<String>> {
    let all = all();
    names.iter().map(|n| {
        let name = crate::claude::plain(n.as_str().context("tools is a list of names")?);
        ensure!(all.iter().any(|t| t["function"]["name"] == name), "there is no tool {name}");
        Ok(name.into())
    }).collect()
}

fn all() -> Vec<Value> {
    let node = json!({"type": "string", "description": "Node to run on. Default: this chat's node."});
    let here = |name: &str, description: &str, required: Value, properties: Value| {
        json!({"type": "function", "function": {"name": name, "description": description,
            "parameters": {"type": "object", "properties": properties, "required": required}}})
    };
    let tool = |name: &str, description: &str, required: Value, mut properties: Value| {
        properties["node"] = node.clone();
        here(name, description, required, properties)
    };
    let string = json!({"type": "string"});
    vec![
        tool("terminal", "Run a shell command (bash; PowerShell on Windows). Returns stdout and stderr together.", json!(["command"]), json!({
            "command": {"type": "string"}, "workdir": {"type": "string", "description": "Default: the working folder of this chat, or the home folder."},
            "timeout": {"type": "integer", "description": "Seconds, default 600. The command is killed after that. No limit in the background, unless you give one."},
            "background": {"type": "boolean", "description": "Return at once and let it run, for servers and long work. A message with the output comes when it ends, so there is no need to wait or to ask."}})),
        tool("execute_code", "Run a Python program, for work with data and logic that would be awkward in a shell. Returns what it prints. Each run starts anew.", json!(["code"]), json!({
            "code": string, "workdir": string, "timeout": {"type": "integer", "description": "Seconds, default 600."}})),
        here("jobs", "Your background commands that are still running.", json!(["action"]), json!({
            "action": {"type": "string", "enum": ["list", "output", "stop"]}, "id": {"type": "string", "description": "For output and stop."}})),
        tool("read_file", "Read a text file, or look at a picture (PNG, JPEG, GIF, WebP).", json!(["path"]), json!({
            "path": {"type": "string"}, "offset": {"type": "integer", "description": "First line, from 1."}, "limit": {"type": "integer", "description": "Lines, default 2000."}})),
        tool("write_file", "Create or replace a whole file.", json!(["path", "content"]), json!({"path": {"type": "string"}, "content": {"type": "string"}})),
        tool("patch", "Change files with a patch: *** Begin Patch / *** Update File: PATH / @@ / context, - and + lines / *** End Patch. Also *** Add File and *** Delete File.",
            json!(["patch"]), json!({"patch": {"type": "string"}, "base_dir": {"type": "string", "description": "Folder that relative paths start from."}})),
        tool("search_files", "Search file contents by regular expression, or find files by name pattern.", json!(["pattern"]), json!({
            "pattern": {"type": "string"}, "path": {"type": "string"}, "target": {"type": "string", "enum": ["content", "files"]},
            "file_glob": {"type": "string"}, "limit": {"type": "integer"}, "context": {"type": "integer"}})),
        tool("browser", "Use the user's own browser, with their logins. Works in tabs the user shared (action tabs lists them) and in tabs you open. Pages are shown as text, with a number at everything that can be used; after click, type and key you get what is new on the page.",
            json!(["action"]), json!({
            "action": {"type": "string", "enum": ["tabs", "open", "goto", "read", "picture", "click", "type", "key", "eval", "close"]},
            "tab": {"type": "integer", "description": "For all but tabs and open."}, "url": {"type": "string", "description": "For open and goto."},
            "own": {"type": "boolean", "description": "For open: in a browser of its own, without the user's logins and unseen by them. The better choice for public pages."},
            "element": {"type": "integer", "description": "For click and type: its number on the page."},
            "text": {"type": "string", "description": "For type: replaces what is there. For a list to choose from: the option."}, "submit": {"type": "boolean", "description": "Press Enter after typing."},
            "key": {"type": "string", "description": "Such as Enter, PageDown or Control+a."}, "script": {"type": "string", "description": "For eval: JavaScript; the last value is returned."},
            "offset": {"type": "integer", "description": "For read: where to go on in a long page."}, "accept": {"type": "boolean", "description": "Answer yes, not no, if the page asks to confirm."}})),
        tool("desktop", "See and use the windows of a machine. Every action but windows returns a picture of the window and its elements, numbered like 3:12; the numbers hold until the window is shown again. Prefer an element to x and y.",
            json!(["action"]), json!({
            "action": {"type": "string", "enum": ["windows", "look", "click", "type", "key", "scroll"]},
            "window": {"type": "integer", "description": "For all but windows, which lists them."}, "element": {"type": "string", "description": "What to click, or where to type or scroll."},
            "x": {"type": "integer", "description": "With y, instead of element: a place in the picture."}, "y": {"type": "integer"},
            "button": {"type": "string", "enum": ["left", "right", "middle"]}, "count": {"type": "integer", "description": "2 for a double click."},
            "text": {"type": "string", "description": "For type. Goes where the focus is unless you name an element."}, "key": {"type": "string", "description": "Such as Enter, F5 or Control+s."},
            "direction": {"type": "string", "enum": ["up", "down", "left", "right"]}, "amount": {"type": "integer", "description": "For scroll: steps, default 3."},
            "background": {"type": "boolean", "description": "Leave the window behind others. Not every program reacts then."}})),
        here("web_search", "Search the web. Returns titles, addresses and a few words of each page; read a page with web_extract.", json!(["query"]), json!({"query": string})),
        here("web_extract", "Read a page of the web as Markdown, without the user's logins.", json!(["url"]), json!({"url": string, "offset": {"type": "integer", "description": "Where to go on in a long page."}})),
        here("clarify", "Ask the user a question and wait for the answer. Only when it changes what you do and you cannot find it out yourself.", json!(["question"]), json!({
            "question": string, "choices": {"type": "array", "items": string, "description": "Likely answers, the one you would take first. The user can always answer something else."}})),
        here("todo", "Keep a list of the steps of longer work, and show it to the user. Replaces the whole list.", json!(["todos"]), json!({
            "todos": {"type": "array", "items": {"type": "object", "properties": {"content": string, "status": {"type": "string", "enum": ["pending", "in_progress", "done", "dropped"]}}, "required": ["content", "status"]}}})),
        here("session_search", "Search what was said in earlier chats, or read on in one of them.", json!([]), json!({
            "query": {"type": "string", "description": "Words that must all be there."}, "limit": {"type": "integer"},
            "session_id": {"type": "string", "description": "Read this chat instead."}, "from": {"type": "integer", "description": "The entry to start from."}})),
        here("node_list", "The machines you can work on, and what each allows.", json!([]), json!({})),
        here("skills_list", "Find skills by words in their names and descriptions.", json!([]), json!({"query": string})),
        here("skill_view", "Read a skill, or another file of it.", json!(["name"]), json!({"name": string, "file": {"type": "string", "description": "Such as references/api.md. Default: the skill itself."}})),
        here("skill_manage", "Keep how to do a kind of work as a skill, or correct one. Skills are files with a head: ---, name, description (when to use it, in one line), ---, then the instructions.", json!(["action", "name"]), json!({
            "action": {"type": "string", "enum": ["create", "patch", "write", "delete"], "description": "patch replaces old by content; write replaces a whole file; delete without file deletes the skill."},
            "name": string, "file": {"type": "string", "description": "Default: SKILL.md."}, "content": string, "old": {"type": "string", "description": "For patch: text that is in the file once."}})),
        here("memory", "Change the notes that every chat gets at its start. Only short facts that matter in all chats; how to do things belongs into a skill.", json!(["action"]), json!({
            "action": {"type": "string", "enum": ["add", "replace", "remove"]}, "target": {"type": "string", "enum": ["memory", "user"], "description": "user: who the user is and what they like. memory: anything else."},
            "text": string, "old": {"type": "string", "description": "For replace and remove: part of the entry."}})),
        here("recall", "Search the long memory: decisions, preferences and facts from all earlier chats.", json!(["query"]), json!({"query": string})),
        here("retain", "Keep a fact in the long memory. It will be read without this chat, so it must be clear by itself.", json!(["text"]), json!({"text": string, "context": string})),
        here("reflect", "Have a question answered from all that the long memory holds. Slower than recall.", json!(["query"]), json!({"query": string})),
        here("agent_spawn", "Start another assistant for a task of its own, beside your work. It sees nothing of this chat, so the task must say all it needs. Its result comes as a message.", json!(["task"]), json!({
            "task": string, "title": string, "model": {"type": "string", "description": "provider/model. Default: yours."}, "effort": {"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"]},
            "node": {"type": "string", "description": "Default: this chat's node."}, "workdir": string, "tools": {"type": "array", "items": string, "description": "Names of the only tools it gets. Default: all of yours."},
            "worktree": {"type": "boolean", "description": "Give it a git worktree of workdir on a new branch, so that agents do not get in each other's way."}})),
        here("agent_send", "Say something to an agent: an answer, a correction, or more work for one that has ended, which goes on where it was. As an agent: to the one who started you.", json!(["text"]), json!({"agent": {"type": "string", "description": "Its id. Not needed as an agent."}, "text": string})),
        here("agent_list", "Your agents, what they do and the last each said.", json!([]), json!({})),
        here("agent_stop", "Stop an agent.", json!(["agent"]), json!({"agent": string})),
        here("schedule", "Have something done later or again and again, in a chat of its own.", json!(["action"]), json!({
            "action": {"type": "string", "enum": ["add", "list", "remove"]}, "id": {"type": "string", "description": "For remove."},
            "when": {"type": "string", "description": "Five fields of cron, a time such as 2026-12-28 09:30, or from now: +90m, +2h, +1d."},
            "task": {"type": "string", "description": "What to do. Nothing of this chat is known there."}, "command": {"type": "string", "description": "Instead of task: a shell command, run without a model."},
            "title": string, "node": string, "model": string, "workdir": string})),
    ]
}

/// A call that must not run beside others: it changes files, or there is only one of what it uses.
pub fn alone(name: &str) -> bool { matches!(name, "patch" | "write_file" | "browser" | "desktop") }

pub fn background(c: &crate::store::Call) -> bool { c.name == "terminal" && serde_json::from_str::<Value>(&c.arguments).is_ok_and(|a| a["background"] == true) }

/// How a background command is named to the model.
pub fn short(id: &str) -> &str { &id[..id.len().min(8)] }

/// A relative path starts at the working folder of the chat, if it has one.
fn from(workdir: &str, path: &str) -> String {
    let rooted = path.starts_with(['/', '\\', '~']) || path.as_bytes().get(1) == Some(&b':');
    if workdir.is_empty() || rooted { path.into() } else if path.is_empty() { workdir.into() } else { format!("{}/{path}", workdir.trim_end_matches(['/', '\\'])) }
}

pub fn request(id: &str, name: &str, arguments: &str, workdir: &str) -> Result<RunRequest> {
    let a: Value = serde_json::from_str(if arguments.trim().is_empty() { "{}" } else { arguments }).context("the arguments are not valid JSON")?;
    let text = |k: &str| a[k].as_str().with_context(|| format!("{name} needs {k}"));
    let or_empty = |k: &str| a[k].as_str().unwrap_or_default().to_string();
    let number = |k: &str, otherwise: u64| a[k].as_u64().unwrap_or(otherwise).min(u32::MAX.into()) as u32;
    let mut timeout = 120;
    let op = match name {
        "terminal" => {
            timeout = match a["timeout"].as_u64() { Some(t) => t.clamp(1, 86_400), None if a["background"] == true => 0, None => TIMEOUT_S };
            Op::Exec(Exec { command: text("command")?.into(), cwd: from(workdir, &or_empty("workdir")), python: false })
        }
        "execute_code" => { timeout = a["timeout"].as_u64().unwrap_or(TIMEOUT_S).clamp(1, 86_400); Op::Exec(Exec { command: text("code")?.into(), cwd: from(workdir, &or_empty("workdir")), python: true }) }
        "read_file" => Op::ReadFile(ReadFile { path: from(workdir, text("path")?), first_line: number("offset", 1), lines: number("limit", 2000) }),
        "write_file" => Op::WriteFile(WriteFile { path: from(workdir, text("path")?), text: text("content")?.into() }),
        "patch" => Op::Patch(Patch { patch: text("patch")?.into(), base_dir: from(workdir, &or_empty("base_dir")) }),
        "search_files" => Op::Search(Search { pattern: text("pattern")?.into(), path: from(workdir, &or_empty("path")), names: a["target"] == "files", glob: or_empty("file_glob"),
            limit: number("limit", 50), context: number("context", 0) }),
        "browser" => {
            let id = |k: &str| a[k].as_i64().with_context(|| format!("{} needs {k}", a["action"]));
            let action = match text("action")? {
                "tabs" => Action::Tabs(Empty {}),
                "open" => Action::Open(text("url")?.into()),
                "goto" => Action::Goto(text("url")?.into()),
                "read" => Action::Read(number("offset", 0)),
                "picture" => Action::Picture(Empty {}),
                "click" => Action::Click(id("element")?),
                "type" => Action::Type(Type { element: id("element")?, text: text("text")?.into(), submit: a["submit"] == true }),
                "key" => Action::Key(text("key")?.into()),
                "eval" => Action::Script(text("script")?.into()),
                "close" => Action::Close(Empty {}),
                other => bail!("the browser has no action {other}"),
            };
            let tab = if matches!(action, Action::Tabs(_) | Action::Open(_)) { 0 } else { id("tab")? };
            Op::Browser(Browser { tab, accept: a["accept"] == true, own: a["own"] == true, action: Some(action) })
        }
        "desktop" => {
            let action = match text("action")? {
                "windows" => Do::Windows(Empty {}),
                "look" => Do::Look(Empty {}),
                "click" => Do::Click(Click { button: or_empty("button"), count: number("count", 1) }),
                "type" => Do::Type(text("text")?.into()),
                "key" => Do::Key(text("key")?.into()),
                "scroll" => Do::Scroll(Scroll { direction: text("direction")?.into(), amount: number("amount", 3) }),
                other => bail!("the desktop has no action {other}"),
            };
            let window = if let Do::Windows(_) = action { 0 } else { a["window"].as_i64().context("window is missing; action windows lists them")? };
            let place = |k: &str| a[k].as_f64().map(|v| v as i32);
            Op::Desktop(Desktop { window, element: or_empty("element"), x: place("x"), y: place("y"), background: a["background"] == true, action: Some(action) })
        }
        _ => bail!("there is no tool named {name}"),
    };
    Ok(RunRequest { call_id: id.into(), offset: 0, timeout_ms: (timeout * 1000) as u32, op: Some(op) })
}

/// The result as the model reads it.
pub fn render(done: &Done, out: &Output) -> String {
    let mut text = match &done.result { None => out.text(), Some(r) => cut(shown(r)) };
    let note = match done.status() {
        Status::Ok if done.exit_code != 0 => format!("[exit code {}]", done.exit_code),
        Status::Ok => String::new(),
        Status::Failed => format!("[failed] {}", done.error),
        Status::Timeout => format!("[timed out and was stopped] {}", done.error),
        Status::Cancelled => format!("[stopped by the user] {}", done.error),
        Status::Lost => format!("[result unknown] {}. Check before running it again.", done.error),
    };
    if !note.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') { text.push('\n') }
        text += note.trim_end();
    }
    if text.is_empty() { "[no output]".into() } else { text }
}

fn shown(r: &Outcome) -> String {
    match r {
        Outcome::File(f) if f.encoding.starts_with("image/") => format!("[{}]", f.encoding),
        Outcome::File(f) => {
            let last = f.first_line as usize + f.text.lines().count();
            let format = if f.encoding == "UTF-8" { String::new() } else { format!(", {}", f.encoding) };
            if f.text.is_empty() { return format!("[no lines from {}; the file has {}{format}]", f.first_line, f.total_lines) }
            format!("[lines {}-{} of {}{format}]\n{}", f.first_line, last - 1, f.total_lines, f.text)
        }
        Outcome::Changed(c) => format!("{}\n{}{}", c.files.join("\n"), c.diff, checked(c)),
        Outcome::Found(f) => found(f),
        Outcome::Seen(s) => seen(s),
        Outcome::Screen(s) => screen(s),
    }
}

fn screen(s: &Screen) -> String {
    let row = |w: &Window| format!("window {}: {} ({}) {}x{}{}\n", w.id, w.title, w.app, w.width, w.height, if w.minimized { " not visible" } else { "" });
    let Some(w) = &s.window else { return if s.windows.is_empty() { "[no windows]".into() } else { s.windows.iter().map(row).collect() } };
    row(w) + &s.notes.iter().map(|n| format!("[{n}]\n")).collect::<String>() + &s.text
}

fn seen(s: &Seen) -> String {
    let row = |t: &Tab| format!("tab {}: {} {}\n", t.id, t.title, t.url);
    let Some(tab) = &s.tab else {
        let text: String = s.tabs.iter().map(row).chain(s.notes.iter().map(|n| format!("[{n}]\n"))).collect();
        return if text.is_empty() { "[no tab is shared; the user shares one with the Hermod button of the browser, or open one]".into() } else { text };
    };
    let mut text = row(tab);
    for t in &s.tabs { text += &format!("[a new tab opened] {}", row(t)) }
    for n in &s.notes { text += &format!("[{n}]\n") }
    if !s.value.is_empty() { return text + &s.value }
    if s.changes { text += if s.text.is_empty() { "[nothing new on the page]\n" } else { "[new on the page]\n" } }
    text += &s.text;
    let shown = s.offset as usize + s.text.chars().count();
    if shown < s.length as usize { text += &if s.changes { "\n[and more; read the page]".into() } else { format!("\n[{} of {} characters; read on with offset {shown}]", shown, s.length) } }
    text
}

fn checked(c: &Changed) -> String {
    let mut text = String::new();
    for p in c.problems.iter().take(MAX_PROBLEMS) { text += &format!("{}:{}:{}: {} {}: {}\n", p.path, p.line, p.column, if p.warning { "warning" } else { "error" }, p.code, p.text) }
    let n = c.problems.len();
    if n > MAX_PROBLEMS { text += &format!("[and {} more]\n", n - MAX_PROBLEMS) }
    if n > 0 { text = format!("[{n} new problems after this edit]\n{text}") } else if !c.checked.is_empty() { text = format!("[no new problems found by {}]\n", c.checked.join(", ")) }
    for u in &c.unchecked { text += &format!("[not checked: {u}]\n") }
    text
}

fn found(f: &Found) -> String {
    let mut text = String::new();
    let mut path = "";
    for l in &f.lines {
        if l.number == 0 { text += &format!("{}\n", l.path); continue }
        if l.path != path { path = &l.path; text += &format!("{path}\n") }
        text += &format!("{}: {}\n", l.number, l.text);
    }
    let returned = f.lines.iter().filter(|l| l.number == 0).count() as u64;
    text += &match (f.total, returned) {
        (0, _) => "[nothing found]".into(),
        (n, 0) => format!("[{n} matches in {} files]", f.files),
        (n, r) if n > r => format!("[{n} files; the first {r} are shown]"),
        (n, _) => format!("[{n} files]"),
    };
    if f.incomplete { text += " [the search ran out of time; there may be more]" }
    text
}

fn cut(mut text: String) -> String {
    if text.len() > MAX_RESULT {
        text.truncate(text.floor_char_boundary(MAX_RESULT));
        text += "\n[cut here; ask for a smaller part]";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bad_calls_are_explained_to_the_model() {
        let error = |n: &str, a: &str| request("c", n, a, "").unwrap_err().to_string();
        assert_eq!(error("nope", "{}"), "there is no tool named nope");
        assert_eq!(error("terminal", "{}"), "terminal needs command");
        assert_eq!(error("terminal", "{\"command\":"), "the arguments are not valid JSON");
    }

    #[test]
    fn relative_paths_start_at_the_working_folder() {
        let path = |p: &str, w: &str| match request("c", "read_file", &json!({"path": p}).to_string(), w).unwrap().op { Some(Op::ReadFile(r)) => r.path, _ => panic!() };
        assert_eq!([path("a/b", "~/w/"), path("a", ""), path("/a", "/w"), path("~/a", "/w"), path(r"C:\a", r"D:\w")], ["~/w/a/b", "a", "/a", "~/a", r"C:\a"]);
    }

    #[test]
    fn an_agent_is_limited_to_tools_that_exist() {
        assert_eq!(only(&[json!("mcp__hermod__terminal"), json!("read_file")]).unwrap(), ["terminal", "read_file"]);
        assert!(only(&[json!("terminal"), json!("Bash")]).unwrap_err().to_string().contains("Bash"));
    }

    #[test]
    fn a_chat_gets_the_tools_it_can_use() {
        let c: Config = serde_yaml_ng::from_str("{providers: {}, defaults: {model: a/b}, profiles: {default: {node: n}, m: {node: n, memory_bank: b}}, memory: {url: x}}").unwrap();
        let names = |s: &Session| definitions(s, &c).iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let chat = Session { profile_id: "default".into(), ..Default::default() };
        let all = names(&chat);
        assert!(all.contains(&"clarify".into()) && all.contains(&"agent_spawn".into()) && !all.contains(&"recall".into()));
        assert!(names(&Session { profile_id: "m".into(), ..Default::default() }).contains(&"recall".into()));
        let agent = names(&Session { kind: Kind::Agent, depth: 1, parent: Some("p".into()), ..chat.clone() });
        assert!(!agent.contains(&"clarify".into()) && !agent.contains(&"agent_spawn".into()) && agent.contains(&"agent_send".into()));
        assert_eq!(names(&Session { tools: Some(vec!["read_file".into(), "clarify".into()]), kind: Kind::Agent, depth: 1, ..chat }), ["read_file"]);
        for t in super::all() { let n = t["function"]["name"].as_str().unwrap(); assert!(crate::local::NAMES.contains(&n) != t["function"]["parameters"]["properties"].get("node").is_some_and(|n| n["description"].as_str().unwrap_or_default().starts_with("Node to")), "{n}") }
    }
}
