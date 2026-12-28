//! What language servers find wrong after an edit, less what was wrong before it.
//!
//! One server runs per language and project, and stops when it is not used. Servers run project code (build
//! scripts, for one), so only a machine that allows the terminal has them.
use crate::{exec, pb::Problem, text};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{collections::{BTreeMap, HashMap, HashSet}, fs, path::{Path, PathBuf}, process::Stdio, sync::{Arc, Mutex}, time::{Duration, Instant, SystemTime}};
use tokio::{io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, process::{Child, Command}, sync::{mpsc, oneshot, watch}, time::{sleep, timeout, timeout_at}};

/// The edit waits this long. A slower server goes on loading, and reports with a later edit.
const REPLY: Duration = Duration::from_secs(20);
const CHECK: Duration = Duration::from_secs(180);
const IDLE: Duration = Duration::from_secs(600);
/// For servers that publish when they like instead of answering.
const PUBLISH: Duration = Duration::from_secs(10);
/// Such servers often publish syntax and meaning separately.
const SETTLE: Duration = Duration::from_millis(200);
const MAX_PROBLEMS: usize = 100;
/// Folders with no source of the project, in case no .gitignore says so.
const SKIP: [&str; 7] = [".git", ".venv", "venv", "node_modules", "target", "__pycache__", "obj"];

/// Settings by project folder, then by section, as the server knows them.
pub type Projects = BTreeMap<String, Value>;

/// A file that was just changed, and its text before.
#[derive(Debug)]
pub struct Edit { pub path: PathBuf, pub before: Option<String> }

#[derive(Default)]
pub struct Verdict { pub problems: Vec<Problem>, pub checked: Vec<String>, pub unchecked: Vec<String> }

struct Language {
    command: Vec<String>,
    /// Extension and the server's name for the language.
    files: &'static [(&'static str, &'static str)],
    /// What marks the project folder, most significant first.
    markers: &'static [&'static str],
    /// Useless without a marker, and incomplete until it says it has loaded.
    loads_project: bool,
}

fn languages() -> Vec<Language> {
    let l = |command: &str, files, markers, loads_project| Language { command: command.split(' ').map(String::from).collect(), files, markers, loads_project };
    vec![
        l("rust-analyzer", &[("rs", "rust")], &["Cargo.toml"], true),
        l("roslyn-language-server --stdio", &[("cs", "csharp")], &["*.sln", "*.slnx", "*.csproj"], true),
        l("pyright-langserver --stdio", &[("py", "python"), ("pyi", "python")], &["pyrightconfig.json", "pyproject.toml", "setup.py", "setup.cfg", "requirements.txt"], false),
        l("tsrs --lsp --stdio", &[("ts", "typescript"), ("mts", "typescript"), ("cts", "typescript"), ("tsx", "typescriptreact"), ("js", "javascript"), ("mjs", "javascript"), ("cjs", "javascript"), ("jsx", "javascriptreact")],
            &["tsconfig.json", "jsconfig.json", "package.json"], false),
        l("gopls", &[("go", "go")], &["go.work", "go.mod"], false),
        l(POWERSHELL, &[("ps1", "powershell"), ("psm1", "powershell"), ("psd1", "powershell")], &[], false),
    ]
}
/// Its own parser is asked, not a server.
const POWERSHELL: &str = "powershell";

pub struct Lsp { logs: PathBuf, projects: Projects, languages: Vec<Language>, reply: Duration, idle: Duration, slots: Mutex<HashMap<(String, PathBuf), Arc<Slot>>> }

struct Slot {
    command: Vec<String>,
    root: PathBuf,
    settings: Value,
    loads_project: bool,
    server: tokio::sync::Mutex<Option<Server>>,
    used: Mutex<Instant>,
    /// Edits whose problems were not reported yet, with the text before the first of them.
    owed: Mutex<BTreeMap<PathBuf, Option<String>>>,
}

impl Lsp {
    pub fn new(home: &Path, projects: Projects) -> Result<Arc<Self>> {
        let logs = home.join("lsp");
        fs::create_dir_all(&logs)?;
        Ok(Arc::new(Lsp { logs, projects, languages: languages(), reply: REPLY, idle: IDLE, slots: Default::default() }))
    }

    pub async fn check(self: &Arc<Self>, edits: Vec<Edit>) -> Verdict {
        let until = tokio::time::Instant::now() + self.reply;
        let mut v = Verdict::default();
        let mut by_server: Vec<(Arc<Slot>, Vec<Edit>)> = vec![];
        let mut scripts = vec![];
        for mut e in edits {
            let extension = e.path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
            let Some(l) = self.languages.iter().find(|l| l.files.iter().any(|(x, _)| *x == extension)) else { continue };
            // Servers answer with the real path.
            e.path = real(&e.path);
            if l.command[0] == POWERSHELL { scripts.push(e); continue }
            match self.slot(l, &e.path).await {
                Ok(s) => match by_server.iter_mut().find(|(other, _)| Arc::ptr_eq(other, &s)) { Some((_, all)) => all.push(e), None => by_server.push((s, vec![e])) },
                Err(why) => v.unchecked.push(format!("{}: {why:#}", l.command[0])),
            }
        }
        if !scripts.is_empty() {
            match timeout_at(until, script_problems(&scripts)).await.unwrap_or_else(|_| Err(anyhow!("no result within {:?}", self.reply))) {
                Ok(p) => { v.problems.extend(p); v.checked.push(POWERSHELL.into()) }
                Err(why) => v.unchecked.push(format!("{POWERSHELL}: {why:#}")),
            }
        }
        // In tasks of their own: whoever is late goes on.
        let running: Vec<_> = by_server.into_iter().map(|(s, edits)| (s.clone(), tokio::spawn(self.clone().judge(s, edits)))).collect();
        for (slot, mut task) in running {
            let name = &slot.command[0];
            match timeout_at(until, &mut task).await {
                Ok(Ok(Ok((reported, problems)))) => {
                    slot.owed.lock().unwrap().retain(|p, _| !reported.contains(p));
                    v.problems.extend(problems);
                    v.checked.push(name.clone());
                }
                Ok(Ok(Err(why))) => v.unchecked.push(format!("{name}: {why:#}")),
                Ok(Err(why)) => v.unchecked.push(format!("{name}: {why}")),
                Err(_) => v.unchecked.push(format!("{name} is still loading {}; what it finds will come with a later edit", slot.root.display())),
            }
        }
        v.unchecked.sort();
        v.unchecked.dedup();
        v.problems.truncate(MAX_PROBLEMS);
        v
    }

    async fn slot(&self, l: &Language, path: &Path) -> Result<Arc<Slot>> {
        let configured = self.projects.iter().map(|(p, s)| (real(&crate::place(p, &crate::home())), s)).filter(|(p, _)| path.starts_with(p)).max_by_key(|(p, _)| p.components().count());
        let mut settings = configured.as_ref().map_or(json!({}), |(_, s)| (*s).clone());
        let mut root = find_root(path, l.markers, l.loads_project)?;
        match &*l.command[0] {
            "rust-analyzer" => {
                root = cargo_workspace(&root).await.unwrap_or(root);
                let s = &mut settings["rust-analyzer"];
                // Only what it knows by itself is asked for, not what cargo says.
                s["checkOnSave"] = json!(false);
                // It still builds the build scripts. In a folder of its own, so that no cargo has to wait for it.
                s["cargo"]["targetDir"] = json!(true);
                // Nobody types here, so nothing needs to be known before it is asked.
                s["cachePriming"]["enable"] = json!(false);
            }
            "pyright-langserver" => if let Some(python) = find_python(path, &root) && settings["python"]["pythonPath"].is_null() { settings["python"]["pythonPath"] = json!(python) },
            _ => {}
        }
        if let Some((p, _)) = configured && !l.loads_project { root = p }
        let mut slots = self.slots.lock().unwrap();
        let slot = slots.entry((format!("{:?} {settings}", l.command), root.clone())).or_insert_with(|| Arc::new(Slot {
            command: l.command.clone(), root, settings, loads_project: l.loads_project, server: Default::default(), used: Mutex::new(Instant::now()), owed: Default::default() }));
        Ok(slot.clone())
    }

    /// The new problems of these edits and of those still owed, and the files that were looked at.
    async fn judge(self: Arc<Self>, slot: Arc<Slot>, edits: Vec<Edit>) -> Result<(Vec<PathBuf>, Vec<Problem>)> {
        let mut server = slot.server.lock().await;
        let files = {
            let mut owed = slot.owed.lock().unwrap();
            for e in edits { owed.entry(e.path).or_insert(e.before); }
            owed.clone()
        };
        let work = async {
            if server.as_ref().is_some_and(Server::is_dead) && let Some(s) = server.take() { s.stop().await }
            if server.is_none() { *server = Some(Server::start(&slot, &self.logs).await?) }
            let ids: HashMap<&str, &str> = self.languages.iter().flat_map(|l| l.files).copied().collect();
            server.as_mut().unwrap().new_problems(&files, &ids).await
        };
        let result = timeout(CHECK, work).await.unwrap_or_else(|_| Err(anyhow!("no result within {CHECK:?}")));
        if result.is_err() {
            slot.owed.lock().unwrap().clear();
            if let Some(s) = server.take() { s.stop().await }
        }
        *slot.used.lock().unwrap() = Instant::now();
        let (idle, watched) = (self.idle, slot.clone());
        tokio::spawn(async move {
            sleep(idle).await;
            let mut server = watched.server.lock().await;
            if watched.used.lock().unwrap().elapsed() >= idle && let Some(s) = server.take() { s.stop().await }
        });
        Ok((files.into_keys().collect(), result?))
    }

    pub async fn close(&self) {
        let slots: Vec<_> = self.slots.lock().unwrap().values().cloned().collect();
        for s in slots {
            // One that is busy is not waited for; it ends when its input does.
            if let Ok(mut server) = s.server.try_lock() && let Some(s) = server.take() { s.stop().await }
        }
    }
}

/// Without links, and without the prefix Windows puts before such paths.
fn real(path: &Path) -> PathBuf {
    let p = fs::canonicalize(path).unwrap_or_else(|_| path.into());
    match p.to_string_lossy().strip_prefix(r"\\?\") { Some(s) if !s.starts_with("UNC") => s.into(), _ => p }
}

fn has(folder: &Path, marker: &str) -> bool {
    match marker.strip_prefix('*') {
        None => folder.join(marker).exists(),
        Some(end) => fs::read_dir(folder).is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().ends_with(end)))),
    }
}

/// The project folder of a file, looked for up to its repository or the home folder.
fn find_root(path: &Path, markers: &[&str], needed: bool) -> Result<PathBuf> {
    let home = real(&crate::home());
    let mut folders = vec![];
    for f in path.ancestors().skip(1).take_while(|f| *f != home && f.parent().is_some()) {
        folders.push(f);
        if f.join(".git").exists() { break }
    }
    if let Some(f) = markers.iter().find_map(|m| folders.iter().find(|f| has(f, m))) { return Ok(f.to_path_buf()) }
    ensure!(!needed, "there is no {} above the file", markers.join(" or "));
    let last = folders.last().context("the file is not inside a project folder")?;
    Ok(if last.join(".git").exists() { last } else { folders[0] }.to_path_buf())
}

/// One server for a whole workspace, not one per crate.
async fn cargo_workspace(crate_folder: &Path) -> Option<PathBuf> {
    let mut c = Command::new(find("cargo").ok()?);
    c.args(["locate-project", "--workspace", "--message-format", "plain"]).current_dir(crate_folder).stdin(Stdio::null());
    exec::quiet(&mut c);
    let out = c.output().await.ok()?;
    Some(real(Path::new(String::from_utf8(out.stdout).ok()?.trim()).parent().filter(|p| p.is_absolute())?))
}

/// The nearest virtual environment with something installed; an empty one knows no imports.
fn find_python(path: &Path, root: &Path) -> Option<PathBuf> {
    let up_to = path.ancestors().skip(1).take_while(|f| f.starts_with(root));
    up_to.flat_map(|f| [f.join(".venv"), f.join("venv")]).find_map(|venv| {
        let python = [venv.join("Scripts/python.exe"), venv.join("bin/python")].into_iter().find(|p| p.exists())?;
        let mut packages = vec![venv.join("Lib/site-packages")];
        packages.extend(fs::read_dir(venv.join("lib")).into_iter().flatten().flatten().map(|e| e.path().join("site-packages")));
        packages.iter().any(|p| has(p, "*.dist-info")).then_some(python)
    })
}

/// A program, also where installers put them without telling the PATH of a service.
fn find(name: &str) -> Result<PathBuf> {
    if Path::new(name).is_absolute() { return Ok(name.into()) }
    let home = crate::home();
    let store = home.join(".dotnet/tools/.store").join(name);
    if cfg!(windows) && name.starts_with("roslyn") {
        // The .cmd made by dotnet loses --stdio.
        let walk = ignore::WalkBuilder::new(&store).standard_filters(false).build().flatten();
        if let Some(e) = walk.filter(|e| e.file_name() == "Microsoft.CodeAnalysis.LanguageServer.exe").max_by_key(|e| e.metadata().ok().and_then(|m| m.modified().ok())) { return Ok(e.into_path()) }
    }
    let mut folders: Vec<PathBuf> = std::env::var_os("PATH").iter().flat_map(std::env::split_paths).collect();
    folders.extend([".cargo/bin", ".dotnet/tools", ".local/bin", "go/bin"].map(|f| home.join(f)));
    if let Some(d) = std::env::var_os("APPDATA") { folders.push(Path::new(&d).join("npm")) }
    let endings: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    folders.iter().flat_map(|f| endings.iter().map(move |e| f.join(format!("{name}{e}")))).find(|p| p.is_file()).context("not installed on this machine")
}

fn uri(path: &Path) -> String {
    let p = path.to_string_lossy();
    let p = if cfg!(windows) { p.replace('\\', "/") } else { p.into_owned() };
    let mut out = String::from(if p.starts_with('/') { "file://" } else { "file:///" });
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"/:-_.~".contains(&b) { out.push(b as char) } else { out += &format!("%{b:02X}") }
    }
    out
}

/// Servers write the same file in other ways: `file:///c%3A/x` for our `file:///C:/x`.
fn same(uri: &str) -> String {
    let (mut out, mut rest) = (vec![], uri.as_bytes());
    while let [b, tail @ ..] = rest {
        let hex = (*b == b'%').then(|| tail.get(..2).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok())).flatten();
        out.push(hex.unwrap_or(*b));
        rest = if hex.is_some() { &tail[2..] } else { tail };
    }
    let s = String::from_utf8_lossy(&out).into_owned();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

type Answer = Result<Value, (i64, String)>;

/// What the reader of a server's output shares with the rest.
struct Shared {
    /// None once the server is gone.
    waiting: Mutex<Option<HashMap<i64, oneshot::Sender<Answer>>>>,
    published: Mutex<HashMap<String, (i64, Option<Vec<Value>>)>>, // by same(uri): the version we sent, and what was said about it
    news: watch::Sender<()>,
    ready: watch::Sender<bool>,
    to: mpsc::UnboundedSender<Value>,
}

struct Server {
    child: Child,
    shared: Arc<Shared>,
    root: PathBuf,
    log: PathBuf,
    next: i64,
    whole: bool, // takes a changed text without a range
    pull: bool,
    dotnet: bool,
    open: BTreeMap<PathBuf, String>,
    seen: Option<HashMap<PathBuf, (SystemTime, u64)>>,
}

impl Server {
    async fn start(slot: &Slot, logs: &Path) -> Result<Server> {
        let name = &slot.command[0];
        let short: String = Path::new(name).file_stem().unwrap_or_default().to_string_lossy().chars().take(40).collect();
        let log = logs.join(format!("{short}-{}.log", slot.root.file_name().unwrap_or_default().to_string_lossy()));
        let mut c = Command::new(find(name)?);
        c.args(&slot.command[1..]).current_dir(&slot.root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(fs::File::create(&log)?).kill_on_drop(true);
        exec::quiet(&mut c);
        let seen = snapshot(&slot.root).await;
        let mut child = c.spawn()?;
        let (mut stdin, stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        let (to, mut outgoing) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            while let Some(m) = outgoing.recv().await {
                let body = m.to_string();
                if stdin.write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.is_err() || stdin.flush().await.is_err() { break }
            }
        });
        let shared = Arc::new(Shared { waiting: Mutex::new(Some(HashMap::new())), published: Default::default(), news: watch::channel(()).0, ready: watch::channel(!slot.loads_project).0, to });
        let folder = json!({"uri": uri(&slot.root), "name": slot.root.file_name().unwrap_or_default().to_string_lossy()});
        tokio::spawn(listen(stdout, shared.clone(), slot.settings.clone(), folder.clone()));
        let mut s = Server { child, shared, root: slot.root.clone(), log, next: 0, whole: true, pull: true, dotnet: name.starts_with("roslyn"), open: BTreeMap::new(), seen };
        let about = s.ask("initialize", json!({
            "processId": std::process::id(), "rootUri": folder["uri"], "workspaceFolders": [folder], "initializationOptions": slot.settings.get(name),
            "capabilities": {
                "workspace": {"workspaceFolders": true, "configuration": true, "didChangeWatchedFiles": {"dynamicRegistration": true}},
                "textDocument": {"synchronization": {"didSave": true}, "diagnostic": {"dynamicRegistration": true}, "publishDiagnostics": {"versionSupport": true}},
                "experimental": {"serverStatusNotification": true}}})).await.map_err(|(_, e)| anyhow!(e))?;
        let sync = &about["capabilities"]["textDocumentSync"];
        s.whole = sync.get("change").unwrap_or(sync).as_i64().unwrap_or(1) == 1; // Roslyn ends when a range is missing
        s.tell("initialized", json!({}));
        if s.dotnet { s.open_dotnet()? }
        Ok(s)
    }

    /// Roslyn finds no compile errors until it is told what to load.
    fn open_dotnet(&self) -> Result<()> {
        let mut all: Vec<PathBuf> = fs::read_dir(&self.root)?.flatten().map(|e| e.path()).collect();
        all.sort();
        let of = |e: &str| all.iter().filter(|p| p.extension().is_some_and(|x| x == e)).map(|p| uri(p)).collect::<Vec<_>>();
        match of("sln").first().or(of("slnx").first()) {
            Some(s) => self.tell("solution/open", json!({"solution": s})),
            None => self.tell("project/open", json!({"projects": of("csproj")})),
        }
        Ok(())
    }

    fn is_dead(&self) -> bool { self.shared.waiting.lock().unwrap().is_none() }

    fn last_words(&self) -> String {
        let log = fs::read(&self.log).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        format!("it ended ({})", log.lines().find(|l| !l.trim().is_empty()).map_or("without a word".into(), |l| l.trim().chars().take(200).collect::<String>()))
    }

    fn tell(&self, method: &str, params: Value) { let _ = self.shared.to.send(json!({"jsonrpc": "2.0", "method": method, "params": params})); }

    async fn ask(&mut self, method: &str, params: Value) -> Answer {
        self.next += 1;
        let (tx, rx) = oneshot::channel();
        match &mut *self.shared.waiting.lock().unwrap() { Some(w) => { w.insert(self.next, tx); } None => return Err((0, self.last_words())) }
        let _ = self.shared.to.send(json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}));
        match rx.await { Ok(a) => a, Err(_) => Err((0, self.last_words())) }
    }

    async fn stop(mut self) {
        if timeout(Duration::from_secs(5), self.ask("shutdown", Value::Null)).await.is_ok_and(|a| a.is_ok()) {
            self.tell("exit", Value::Null);
            if timeout(Duration::from_secs(5), self.child.wait()).await.is_ok() { return }
        }
        exec::kill(&mut self.child).await;
        let _ = self.child.wait().await;
    }

    /// Make the server see `text` in `path`, whatever the disk has.
    fn hold(&mut self, path: &Path, text: &str, ids: &HashMap<&str, &str>) {
        if self.open.get(path).is_some_and(|t| t == text) { return }
        let u = uri(path);
        self.next += 1;
        let version = self.next; // never used twice, so that late news of an older text is known for what it is
        self.shared.published.lock().unwrap().insert(same(&u), (version, None));
        match self.open.insert(path.into(), text.into()) {
            None => {
                let extension = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
                self.tell("textDocument/didOpen", json!({"textDocument": {"uri": u, "languageId": ids.get(&*extension), "version": version, "text": text}}));
            }
            Some(old) => {
                let mut change = json!({"text": text});
                if !self.whole {
                    let last = old.rsplit('\n').next().unwrap_or_default();
                    change["range"] = json!({"start": {"line": 0, "character": 0}, "end": {"line": old.matches('\n').count(), "character": last.encode_utf16().count()}});
                }
                self.tell("textDocument/didChange", json!({"textDocument": {"uri": u, "version": version}, "contentChanges": [change]}));
            }
        }
        self.tell("textDocument/didSave", json!({"textDocument": {"uri": u}}));
    }

    /// Tell what changed on the disk since the last time: other commands and people change files too.
    async fn catch_up(&mut self, ids: &HashMap<&str, &str>) {
        if let Some(now) = snapshot(&self.root).await {
            let before = self.seen.take().unwrap_or_default();
            let mut changes: Vec<Value> = now.iter().filter(|(p, s)| before.get(*p) != Some(s)).map(|(p, _)| json!({"uri": uri(p), "type": if before.contains_key(p) { 2 } else { 1 }})).collect();
            changes.extend(before.keys().filter(|p| !now.contains_key(*p)).map(|p| json!({"uri": uri(p), "type": 3})));
            if !changes.is_empty() { self.tell("workspace/didChangeWatchedFiles", json!({"changes": changes})) }
            self.seen = Some(now);
        }
        for path in self.open.keys().cloned().collect::<Vec<_>>() {
            match text::read(&path) {
                Ok((t, _)) => self.hold(&path, &t, ids),
                Err(_) => { self.open.remove(&path); self.tell("textDocument/didClose", json!({"textDocument": {"uri": uri(&path)}})) }
            }
        }
    }

    async fn new_problems(&mut self, files: &BTreeMap<PathBuf, Option<String>>, ids: &HashMap<&str, &str>) -> Result<Vec<Problem>> {
        self.catch_up(ids).await;
        let now: Vec<(&PathBuf, String)> = files.keys().filter_map(|p| Some((p, text::read(p).ok()?.0))).collect();
        for (p, t) in &now { self.hold(p, t, ids) }
        let mut found = vec![];
        for (p, _) in &now { found.extend(self.problems(p).await?) }
        let before: Vec<(&PathBuf, &String)> = now.iter().filter_map(|(p, _)| Some((*p, files[*p].as_ref()?))).collect();
        if found.is_empty() || before.is_empty() { return Ok(found) }
        for (p, t) in &before { self.hold(p, t, ids) }
        let mut old = vec![];
        for (p, _) in &before { old.extend(self.problems(p).await?) }
        for (p, t) in &now { self.hold(p, t, ids) }
        Ok(without(found, &old))
    }

    /// Roslyn knows a new file at first without its project, and then finds none of the errors that need it.
    async fn wait_for_project(&mut self, uri: &str) -> Result<()> {
        for _ in 0..50 {
            let a = self.ask("textDocument/_vs_getProjectContexts", json!({"_vs_textDocument": {"uri": uri}})).await.map_err(|(_, e)| anyhow!(e))?;
            let contexts = a["_vs_projectContexts"].as_array().context("it does not say which project the file is in")?;
            if contexts.iter().any(|c| c["_vs_is_miscellaneous"] != true) { return Ok(()) }
            sleep(Duration::from_millis(200)).await;
        }
        bail!("no project takes in this file")
    }

    async fn problems(&mut self, path: &Path) -> Result<Vec<Problem>> {
        let u = uri(path);
        let mut found = None;
        for _ in 0..6 {
            if self.dotnet { self.wait_for_project(&u).await? }
            // A changed project file makes it load again.
            self.shared.ready.subscribe().wait_for(|r| *r || self.is_dead()).await?;
            if !self.pull { break }
            match self.ask("textDocument/diagnostic", json!({"textDocument": {"uri": u}})).await {
                Ok(mut r) => { found = Some(r["items"].as_array_mut().map(std::mem::take).context("the answer has no list of problems")?); break }
                Err((-32601, _)) => self.pull = false,
                Err((-32802..=-32800, _)) => sleep(Duration::from_millis(500)).await, // it wants to be asked again
                Err((_, e)) => bail!(e),
            }
        }
        if !self.pull {
            let mut news = self.shared.news.subscribe();
            let said = || self.shared.published.lock().unwrap().get(&same(&u)).and_then(|(_, p)| p.clone());
            let wait = async { while said().is_none() && !self.is_dead() { if news.changed().await.is_err() { break } } };
            ensure!(timeout(PUBLISH, wait).await.is_ok(), "nothing published within {PUBLISH:?}");
            ensure!(!self.is_dead(), self.last_words());
            sleep(SETTLE).await;
            found = said();
        }
        Ok(found.context("it kept putting off the answer")?.iter().filter(|d| d["severity"].as_i64().unwrap_or(1) <= 2).map(|d| problem(path, d)).collect())
    }
}

fn problem(path: &Path, d: &Value) -> Problem {
    let at = |k: &str| d["range"]["start"][k].as_u64().unwrap_or(0) as u32 + 1;
    Problem { path: path.to_string_lossy().into(), line: at("line"), column: at("character"), warning: d["severity"] == 2, text: d["message"].as_str().unwrap_or_default().into(),
        code: match &d["code"] { Value::String(s) => s.clone(), Value::Number(n) => n.to_string(), _ => String::new() } }
}

/// What is in `found` but not in `old`. The line does not count: the edit may have moved it.
fn without(found: Vec<Problem>, old: &[Problem]) -> Vec<Problem> {
    let what = |p: &Problem| (p.path.clone(), p.code.clone(), p.text.clone());
    let mut known: HashMap<_, usize> = HashMap::new();
    for p in old { *known.entry(what(p)).or_default() += 1 }
    found.into_iter().filter(|p| match known.get_mut(&what(p)) { Some(n) if *n > 0 => { *n -= 1; false } _ => true }).collect()
}

/// Every file of the project with its time and size, or None when it is too large to look through.
async fn snapshot(root: &Path) -> Option<HashMap<PathBuf, (SystemTime, u64)>> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let until = Instant::now() + Duration::from_secs(2);
        let skip: HashSet<&str> = SKIP.into();
        let walk = ignore::WalkBuilder::new(root).hidden(false).require_git(false).filter_entry(move |e| !skip.contains(&*e.file_name().to_string_lossy())).build();
        let mut all = HashMap::new();
        for e in walk.flatten() {
            if Instant::now() > until { return None }
            if let Ok(m) = e.metadata() && m.is_file() && let Ok(t) = m.modified() { all.insert(e.into_path(), (t, m.len())); }
        }
        Some(all)
    }).await.ok()?
}

async fn message(from: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let mut length = 0;
    loop {
        let mut line = String::new();
        ensure!(from.read_line(&mut line).await? > 0, "end");
        let line = line.trim();
        if line.is_empty() { break }
        if let Some((k, v)) = line.split_once(':') && k.eq_ignore_ascii_case("content-length") { length = v.trim().parse()? }
    }
    ensure!(length < 256 << 20, "too long");
    let mut body = vec![0; length];
    from.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

async fn listen(mut from: impl AsyncBufRead + Unpin, shared: Arc<Shared>, settings: Value, folder: Value) {
    while let Ok(m) = message(&mut from).await {
        let p = &m["params"];
        match m["method"].as_str() {
            // An answer. Its requests to us use the same numbers, so this is looked at first.
            None => if let Some(id) = m["id"].as_i64() && let Some(tx) = shared.waiting.lock().unwrap().as_mut().and_then(|w| w.remove(&id)) {
                let _ = tx.send(match m.get("error") { Some(e) => Err((e["code"].as_i64().unwrap_or(0), e["message"].as_str().unwrap_or("an error without a message").into())), None => Ok(m["result"].clone()) });
            },
            Some(method) if m.get("id").is_some() => {
                let result = match method {
                    "workspace/configuration" => p["items"].as_array().into_iter().flatten().map(|i| i["section"].as_str().unwrap_or_default().split('.').filter(|s| !s.is_empty()).fold(&settings, |v, k| &v[k]).clone()).collect(),
                    "workspace/workspaceFolders" => json!([folder]),
                    _ => Value::Null,
                };
                let _ = shared.to.send(json!({"jsonrpc": "2.0", "id": m["id"], "result": result}));
            }
            Some("textDocument/publishDiagnostics") => {
                if let Some((version, said)) = shared.published.lock().unwrap().get_mut(&same(p["uri"].as_str().unwrap_or_default())) && p["version"].as_i64().is_none_or(|v| v >= *version) {
                    *said = p["diagnostics"].as_array().cloned();
                }
                shared.news.send_replace(());
            }
            Some("workspace/projectInitializationComplete") => { shared.ready.send_replace(true); }
            Some("experimental/serverStatus") => if let Some(q) = p["quiescent"].as_bool() { shared.ready.send_replace(q); },
            _ => {}
        }
    }
    shared.waiting.lock().unwrap().take();
    shared.ready.send_replace(true);
    shared.news.send_replace(());
}

/// The script comes in as input and is parsed, never run.
const PARSE: &str = r#"
$utf8 = New-Object Text.UTF8Encoding $false
$text = (New-Object IO.StreamReader([Console]::OpenStandardInput(), $utf8)).ReadToEnd()
$tokens = $errors = $null
[void][Management.Automation.Language.Parser]::ParseInput($text, [ref]$tokens, [ref]$errors)
$found = @($errors | ForEach-Object { @{ code = $_.ErrorId; message = $_.Message; severity = 1
    range = @{ start = @{ line = $_.Extent.StartLineNumber - 1; character = $_.Extent.StartColumnNumber - 1 } } } })
$json = [Text.Encoding]::UTF8.GetBytes((ConvertTo-Json -Depth 5 -Compress -InputObject $found))
[Console]::OpenStandardOutput().Write($json, 0, $json.Length)
"#;

async fn script_problems(edits: &[Edit]) -> Result<Vec<Problem>> {
    // PowerShell 7 knows newer syntax. A script is fine if either takes it.
    let shells: Vec<PathBuf> = ["powershell", "pwsh"].iter().filter_map(|s| find(s).ok()).collect();
    ensure!(!shells.is_empty(), "not installed on this machine");
    let mut all = vec![];
    for e in edits {
        let Ok((now, _)) = text::read(&e.path) else { continue };
        for (n, shell) in shells.iter().enumerate() {
            let found = parse(shell, &e.path, &now).await?;
            if found.is_empty() { break }
            if n + 1 == shells.len() { all.extend(match &e.before { Some(b) => without(found, &parse(shell, &e.path, b).await?), None => found }) }
        }
    }
    Ok(all)
}

async fn parse(shell: &Path, path: &Path, script: &str) -> Result<Vec<Problem>> {
    let mut c = Command::new(shell);
    c.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &exec::base64_utf16(PARSE)]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    exec::quiet(&mut c);
    let mut child = c.spawn()?;
    child.stdin.take().unwrap().write_all(script.as_bytes()).await?;
    let out = child.wait_with_output().await?;
    let found: Vec<Value> = serde_json::from_slice(&out.stdout).with_context(|| format!("it did not parse the script: {}", String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect::<String>()))?;
    Ok(found.iter().map(|d| problem(path, d)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Finds one error per line with BAD, and one per line `use NAME` when there is no such file in the project.
    /// As Roslyn does, it ends at a change without a range.
    const SERVER: &str = r#"
import json, os, sys, time
from urllib.parse import quote, unquote
mode = sys.argv[1]
if mode == "crash": sys.exit("no component")
out, docs, config = sys.stdout.buffer, {}, None
def send(**m):
    b = json.dumps({"jsonrpc": "2.0", **m}).encode()
    out.write(b"Content-Length: %d\r\n\r\n" % len(b) + b); out.flush()
known = {f for f in os.listdir(".")}
def items(uri):
    found = []
    for i, l in enumerate(docs[uri].split("\n")):
        if "BAD" in l or l.startswith("use ") and l[4:] not in known: found.append({"range": {"start": {"line": i, "character": 0}}, "severity": 1, "code": "E", "message": l})
        if "CONFIG" in l: found.append({"severity": 2, "message": json.dumps(config)})
    return found + [{"severity": 4, "message": "hint"}]
def push(uri, version, diags):
    send(method="textDocument/publishDiagnostics", params={"uri": uri.replace("a", "%61"), "version": version, "diagnostics": diags})
while True:
    n = 0
    while (line := sys.stdin.buffer.readline()).strip(): n = int(line.split(b":")[1])
    if not line: break
    m = json.loads(sys.stdin.buffer.read(n)); k, p = m.get("method"), m.get("params") or {}
    if k is None: config = m["result"]
    if k == "initialize":
        send(id=m["id"], method="workspace/configuration", params={"items": [{"section": "python"}, {"section": "a.b"}]})
        time.sleep(1 if mode == "slow" else 0)
        send(id=m["id"], result={"capabilities": {"textDocumentSync": {"change": 2}}})
    elif k == "workspace/didChangeWatchedFiles":
        for c in p["changes"]:
            name = unquote(c["uri"]).rsplit("/", 1)[1]
            known.discard(name) if c["type"] == 3 else known.add(name)
    elif k in ("textDocument/didOpen", "textDocument/didChange"):
        uri, v = p["textDocument"]["uri"], p["textDocument"]["version"]
        if k.endswith("didChange"):
            c = p["contentChanges"][0]
            if c["range"]["end"]["line"] != docs[uri].count("\n"): break
            push(uri, v - 1, [{"severity": 1, "message": "stale"}])
            docs[uri] = c["text"]
        else: docs[uri] = p["textDocument"]["text"]
        if mode == "push": push(uri, v, items(uri))
    elif k == "textDocument/diagnostic":
        if mode == "push": send(id=m["id"], error={"code": -32601, "message": "no"})
        else: send(id=m["id"], result={"kind": "full", "items": items(p["textDocument"]["uri"])})
    elif k == "shutdown": send(id=m["id"], result=None)
    elif k == "exit": break
"#;

    struct Project { _d: tempfile::TempDir, root: PathBuf, lsp: Arc<Lsp> }
    impl Project {
        fn new(mode: &str, settings: Option<Value>, reply: Duration, idle: Duration) -> Project {
            let d = tempfile::tempdir().unwrap();
            let root = real(d.path()).join("a project");
            fs::create_dir_all(root.join(".git")).unwrap();
            let script = d.path().join("server.py");
            fs::write(&script, SERVER).unwrap();
            let python = find(if cfg!(windows) { "py" } else { "python3" }).unwrap(); // "python" may be the alias that opens the Store
            let language = Language { command: [&python, &script].iter().map(|p| p.to_string_lossy().into()).chain([mode.into()]).collect(), files: &[("py", "python")], markers: &[], loads_project: false };
            let projects = settings.map(|s| (root.to_string_lossy().into_owned(), s)).into_iter().collect();
            let lsp = Arc::new(Lsp { logs: d.path().into(), projects, languages: vec![language], reply, idle, slots: Default::default() });
            Project { _d: d, root, lsp }
        }
        fn normal(mode: &str) -> Project { Project::new(mode, None, REPLY, IDLE) }
        /// Write files and have the edit checked.
        async fn edit(&self, files: &[(&str, &str)]) -> Result<Vec<String>, String> {
            let mut edits = vec![];
            for (name, text) in files {
                let path = self.root.join(name);
                edits.push(Edit { before: fs::read_to_string(&path).ok(), path: path.clone() });
                fs::write(path, text).unwrap();
            }
            let v = self.lsp.check(edits).await;
            if v.unchecked.is_empty() { Ok(v.problems.into_iter().map(|p| p.text).collect()) } else { Err(v.unchecked.join(";")) }
        }
    }
    fn texts(t: &[&str]) -> Result<Vec<String>, String> { Ok(t.iter().map(|s| s.to_string()).collect()) }

    #[tokio::test]
    async fn each_edit_is_told_only_of_the_problems_it_made() {
        for mode in ["pull", "push"] {
            let p = Project::normal(mode);
            assert_eq!(p.edit(&[("a.py", "\nBAD old\n")]).await, texts(&["BAD old"]), "{mode}"); // a new file: all of them
            assert_eq!(p.edit(&[("a.py", "BAD old\nBAD old\nBAD new\n")]).await, texts(&["BAD old", "BAD new"]), "{mode}");
            assert_eq!(p.edit(&[("a.py", "BAD new\n")]).await, texts(&[]), "{mode}");
            assert_eq!(p.edit(&[("a.py", "ok\n"), ("b.py", "BAD b\n")]).await, texts(&["BAD b"]), "{mode}");
            p.lsp.close().await;
        }
    }

    #[tokio::test]
    async fn changes_made_by_others_are_known() {
        let p = Project::normal("pull");
        assert_eq!(p.edit(&[("a.py", "use lib\n")]).await, texts(&["use lib"]));
        fs::write(p.root.join("lib"), "").unwrap();
        assert_eq!(p.edit(&[("b.py", "use lib\n")]).await, texts(&[]));
        fs::remove_file(p.root.join("lib")).unwrap();
        fs::write(p.root.join("a.py"), "BAD by someone else\n").unwrap();
        assert_eq!(p.edit(&[("a.py", "BAD by someone else\nuse lib\n")]).await, texts(&["use lib"]));
    }

    #[tokio::test]
    async fn problems_found_too_late_come_with_the_next_edit() {
        let p = Project::new("slow", None, Duration::from_millis(400), IDLE);
        assert!(p.edit(&[("a.py", "BAD first\n")]).await.unwrap_err().contains("still loading"));
        sleep(Duration::from_millis(1500)).await;
        assert_eq!(p.edit(&[("b.py", "BAD second\n")]).await, texts(&["BAD first", "BAD second"]));
        assert_eq!(p.edit(&[("b.py", "BAD second\n\n")]).await, texts(&[]));
    }

    #[tokio::test]
    async fn a_project_has_its_settings() {
        let p = Project::new("pull", Some(json!({"python": {"x": 1}, "a": {"b": [2]}})), REPLY, IDLE);
        assert_eq!(p.edit(&[("a.py", "CONFIG\n")]).await, texts(&[r#"[{"x": 1}, [2]]"#]));
    }

    #[tokio::test]
    async fn an_unused_server_ends_and_the_next_edit_starts_another() {
        let p = Project::new("pull", None, REPLY, Duration::from_millis(300));
        assert_eq!(p.edit(&[("a.py", "BAD 1\n")]).await, texts(&["BAD 1"]));
        sleep(Duration::from_millis(1500)).await;
        let slot = p.lsp.slots.lock().unwrap().values().next().unwrap().clone();
        assert!(slot.server.lock().await.is_none());
        assert_eq!(p.edit(&[("a.py", "BAD 2\n")]).await, texts(&["BAD 2"]));
    }

    #[tokio::test]
    async fn no_verdict_is_never_silent() {
        assert!(Project::normal("crash").edit(&[("a.py", "")]).await.unwrap_err().contains("it ended (no component)"));
        let mut p = Project::normal("pull");
        Arc::get_mut(&mut p.lsp).unwrap().languages = vec![Language { command: vec!["no-such-server".into()], files: &[("py", "python")], markers: &[], loads_project: false }];
        assert!(p.edit(&[("a.py", "")]).await.unwrap_err().contains("not installed"));
        Arc::get_mut(&mut p.lsp).unwrap().languages = languages();
        assert!(p.edit(&[("a.rs", "")]).await.unwrap_err().contains("no Cargo.toml above"));
    }

    #[test]
    fn projects_and_environments_are_found_from_the_file() {
        let d = tempfile::tempdir().unwrap();
        let repo = real(d.path()).join("work/repo");
        let app = repo.join("src/app");
        for f in ["work/pyproject.toml", "work/repo/.git/x", "work/repo/all.sln", "work/repo/src/app/app.csproj", "work/repo/venv/bin/python", "work/repo/src/.venv/bin/python", "work/repo/venv/lib/python3.12/site-packages/flask-3.dist-info/x"] {
            let f = real(d.path()).join(f);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, "").unwrap();
        }
        let file = app.join("x");
        assert_eq!(find_root(&file, &["*.sln", "*.csproj"], true).unwrap(), repo);
        assert_eq!(find_root(&file, &["*.csproj"], true).unwrap(), app);
        assert_eq!(find_root(&file, &["pyproject.toml"], false).unwrap(), repo);
        assert_eq!(find_python(&file, &repo).unwrap(), repo.join("venv/bin/python"));
        assert_eq!(find_python(&file, &app), None);
    }

    #[test]
    fn the_same_file_is_recognised_however_it_is_written() {
        assert_eq!(uri(Path::new("/a b/設")), "file:///a%20b/%E8%A8%AD");
        assert_eq!(same("file:///%61%20b/%E8%A8%AD%"), "file:///a b/設%");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_scripts_are_parsed_and_not_run() {
        let d = tempfile::tempdir().unwrap();
        let (file, mark) = (d.path().join("s.ps1"), d.path().join("ran"));
        let script = |end: &str| format!("Set-Content '{}' 設定\nif (1) {{\n{end}", mark.display());
        fs::write(&file, script("")).unwrap();
        let found = script_problems(&[Edit { path: file.clone(), before: Some("ok".into()) }]).await.unwrap();
        assert_eq!((found.len(), found[0].line, &*found[0].code), (1, 2, "MissingEndCurlyBrace"));
        assert!(script_problems(&[Edit { path: file.clone(), before: Some(script("")) }]).await.unwrap().is_empty());
        fs::write(&file, script("}")).unwrap();
        assert!(script_problems(&[Edit { path: file, before: None }]).await.unwrap().is_empty());
        assert!(!mark.exists());
    }
}
