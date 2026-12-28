//! The calls of this machine. Each runs once, outlives the connection, and keeps its result until released.
//!
//! `calls/ID.start` exists before the call begins, `ID.done` holds its result, `ID.out` its output.
use crate::{browser::Browser, desktop::Desktop, exec, lsp::{Edit, Lsp, Projects}, patch, picture, pb::{Changed, Done, FileText, Picture, RunEvent, RunRequest, Status, done::Result as Outcome, run_event::Event, run_request::Op}, search, text};
use anyhow::{Result, anyhow, ensure};
use prost::Message;
use std::{collections::HashMap, fs, io::{Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::Duration};
use tokio::sync::{mpsc, watch};

/// How long a call_id is remembered, so that a late repeat cannot run it again.
const KEEP: Duration = Duration::from_secs(7 * 86_400);

pub struct Calls { folder: PathBuf, allow: Vec<Allow>, lsp: Arc<Lsp>, browser: Arc<Browser>, desktop: Desktop, live: Mutex<HashMap<String, Arc<Call>>> }

/// What the owner of this machine lets the core do here.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Allow { Terminal, Files, Browser, Desktop, Audio }

struct Call { done: watch::Sender<Option<Done>>, stop: watch::Sender<bool> }

fn failed(error: impl std::fmt::Display) -> Done { Done { status: Status::Failed.into(), error: error.to_string(), ..Default::default() } }

/// On disk before this returns, so that not even a power cut forgets it.
fn save(path: &Path, data: &[u8]) -> Result<()> {
    let temp = path.with_extension("new");
    let mut f = fs::File::create(&temp)?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::rename(&temp, path)?;
    #[cfg(unix)]
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

impl Calls {
    pub fn open(home: &Path, allow: Vec<Allow>, projects: Projects, browser: Arc<Browser>, desktop: Desktop) -> Result<Arc<Self>> {
        let folder = home.join("calls");
        fs::create_dir_all(&folder)?;
        for entry in fs::read_dir(&folder)?.flatten() {
            let path = entry.path();
            let old = entry.metadata()?.modified()?.elapsed().unwrap_or_default() > KEEP;
            if old { fs::remove_file(&path)?; continue }
            if path.extension().is_some_and(|e| e == "start") && !path.with_extension("done").exists() {
                let lost = Done { status: Status::Lost.into(), error: "the client on that machine stopped while this ran; it may have finished, partly or fully".into(), ..Default::default() };
                save(&path.with_extension("done"), &lost.encode_to_vec())?;
            }
        }
        Ok(Arc::new(Calls { folder, allow, lsp: Lsp::new(home, projects)?, browser, desktop, live: Default::default() }))
    }

    pub fn allows(&self, what: Allow) -> bool { self.allow.contains(&what) }

    pub fn own_browser(&self) -> bool { self.allows(Allow::Browser) && self.browser.has_own() }

    pub fn allowed(&self) -> Vec<String> { self.allow.iter().map(|a| format!("{a:?}").to_lowercase()).collect() }

    fn path(&self, id: &str, kind: &str) -> PathBuf { self.folder.join(format!("{id}.{kind}")) }

    /// Start the call, or find it, and send what it writes from `offset` on and then its result.
    pub fn run(self: &Arc<Self>, r: RunRequest, to: mpsc::Sender<Result<RunEvent, tonic::Status>>) -> Result<()> {
        let id = r.call_id.clone();
        ensure!(!id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "not a call_id");
        let (offset, done) = (r.offset, self.start(r)?);
        let out = self.path(&id, "out");
        tokio::spawn(async move { if let Err(e) = follow(&out, offset, done, &to).await { tracing::debug!(id, "{e:#}"); } });
        Ok(())
    }

    fn start(self: &Arc<Self>, r: RunRequest) -> Result<watch::Receiver<Option<Done>>> {
        let mut live = self.live.lock().unwrap();
        if let Some(c) = live.get(&r.call_id) { return Ok(c.done.subscribe()) }
        let finished = |d: Done| watch::channel(Some(d)).1;
        if let Ok(d) = fs::read(self.path(&r.call_id, "done")) { return Ok(finished(Done::decode(&*d)?)) }
        if self.path(&r.call_id, "start").exists() { return Ok(finished(failed("its result was already delivered"))) }
        save(&self.path(&r.call_id, "start"), b"")?;
        self.note(&r);
        let call = Arc::new(Call { done: watch::channel(None).0, stop: watch::channel(false).0 });
        live.insert(r.call_id.clone(), call.clone());
        let (me, done) = (self.clone(), call.done.subscribe());
        tokio::spawn(async move {
            let id = r.call_id.clone();
            let result = me.work(r, call.stop.subscribe()).await.unwrap_or_else(|e| failed(format!("{e:#}")));
            if let Err(e) = save(&me.path(&id, "done"), &result.encode_to_vec()) { tracing::error!(id, "cannot save the result: {e:#}") }
            me.live.lock().unwrap().remove(&id);
            call.done.send_replace(Some(result));
        });
        Ok(done)
    }

    /// For the owner of this machine: what was done here, in `commands.log`.
    fn note(&self, r: &RunRequest) {
        let what = match &r.op {
            Some(Op::Exec(e)) => serde_json::json!({"run": e.command, "in": e.cwd}), Some(Op::ReadFile(f)) => serde_json::json!({"read": f.path}), Some(Op::WriteFile(f)) => serde_json::json!({"write": f.path}),
            Some(Op::Patch(p)) => serde_json::json!({"patch": p.patch, "in": p.base_dir}), Some(Op::Search(s)) => serde_json::json!({"search": s.pattern, "in": s.path}),
            Some(Op::Browser(b)) => serde_json::json!({"browser": format!("{:?}", b.action), "tab": b.tab}), Some(Op::Desktop(d)) => serde_json::json!({"desktop": format!("{:?}", d.action), "window": d.window}), None => return,
        };
        let time = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
        let path = self.folder.with_file_name("commands.log");
        if fs::metadata(&path).is_ok_and(|m| m.len() > 10 << 20) { let _ = fs::rename(&path, path.with_extension("old.log")); }
        let line = serde_json::json!({"time": time, "call": r.call_id, "did": what});
        let mut options = fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        if let Err(e) = options.open(&path).and_then(|mut f| writeln!(f, "{line}")) { tracing::warn!("cannot write {}: {e}", path.display()) }
    }

    async fn work(&self, r: RunRequest, mut stop: watch::Receiver<bool>) -> Result<Done> {
        let limit = if r.timeout_ms == 0 { Duration::MAX } else { Duration::from_millis(r.timeout_ms.into()) };
        let op = r.op.ok_or_else(|| anyhow!("this client is too old for that call"))?;
        let needs = match op { Op::Exec(_) => Allow::Terminal, Op::Browser(_) => Allow::Browser, Op::Desktop(_) => Allow::Desktop, _ => Allow::Files };
        ensure!(self.allows(needs), "this machine does not allow {needs:?}");
        if let Op::Exec(e) = op { return exec::run(&e, &self.path(&r.call_id, "out"), limit, stop).await }
        let unsure = |status: Status| Done { status: status.into(), error: "it may still have taken effect".into(), ..Default::default() };
        if matches!(op, Op::Browser(_) | Op::Desktop(_)) {
            let act = async {
                let (result, pictures) = match &op {
                    Op::Browser(b) => { let (seen, pictures) = self.browser.act(b).await?; (Outcome::Seen(seen), pictures) }
                    Op::Desktop(d) => { let (screen, pictures) = self.desktop.act(d).await?; (Outcome::Screen(screen), pictures) }
                    _ => unreachable!(),
                };
                anyhow::Ok(Done { result: Some(result), pictures, ..Default::default() })
            };
            return Ok(tokio::select! {
                r = act => r?,
                _ = tokio::time::sleep(limit) => unsure(Status::Timeout),
                _ = stop.wait_for(|s| *s) => unsure(Status::Cancelled),
            });
        }
        let work = tokio::task::spawn_blocking(move || -> Result<(Outcome, Vec<Edit>, Vec<Picture>)> {
            let home = crate::home();
            let (mut edits, mut pictures) = (vec![], vec![]);
            let outcome = match op {
                Op::ReadFile(f) => {
                    let path = crate::place(&f.path, &home);
                    if let Some(p) = picture::read(&path) {
                        let p = p?;
                        let encoding = p.r#type.clone();
                        pictures.push(p);
                        return Ok((Outcome::File(FileText { encoding, ..Default::default() }), edits, pictures));
                    }
                    let (text, format) = text::read(&path)?;
                    let lines: Vec<&str> = text.split_terminator('\n').collect();
                    let first = f.first_line.max(1);
                    let shown = lines.iter().skip(first as usize - 1).take(if f.lines == 0 { usize::MAX } else { f.lines as usize });
                    Outcome::File(FileText { text: shown.map(|l| format!("{l}\n")).collect(), first_line: first, total_lines: lines.len() as u32, encoding: format.name() })
                }
                Op::WriteFile(f) => {
                    let path = crate::place(&f.path, &home);
                    let before = if path.exists() { Some(text::read(&path).map_err(|e| e.context("not replaced"))?) } else { None };
                    text::write(&path, &text::encode(&f.text, &before.as_ref().map(|b| b.1.clone()).unwrap_or_default())?)?;
                    let files = vec![format!("{} {}", if before.is_some() { 'M' } else { 'A' }, f.path)];
                    edits.push(Edit { path, before: before.map(|b| b.0) });
                    Outcome::Changed(Changed { files, ..Default::default() })
                }
                Op::Patch(p) => {
                    let (files, diff, changed) = patch::run(&p.patch, &crate::place(&p.base_dir, &home))?;
                    edits = changed;
                    Outcome::Changed(Changed { files, diff, ..Default::default() })
                }
                Op::Search(s) => Outcome::Found(search::run(&s)?),
                Op::Exec(_) | Op::Browser(_) | Op::Desktop(_) => unreachable!(),
            };
            Ok((outcome, edits, pictures))
        });
        let (mut result, edits, pictures) = tokio::select! {
            r = work => match r? { Ok(r) => r, Err(e) => return Ok(failed(format!("{e:#}"))) },
            // The thread cannot be stopped, so a write may still complete.
            _ = tokio::time::sleep(limit) => return Ok(unsure(Status::Timeout)),
            _ = stop.wait_for(|s| *s) => return Ok(unsure(Status::Cancelled)),
        };
        if let Outcome::Changed(c) = &mut result && self.allows(Allow::Terminal) {
            // The files are written; being stopped now only leaves out the check.
            tokio::select! {
                v = self.lsp.check(edits) => (c.problems, c.checked, c.unchecked) = (v.problems, v.checked, v.unchecked),
                _ = stop.wait_for(|s| *s) => c.unchecked.push("the check was stopped".into()),
            }
        }
        Ok(Done { result: Some(result), pictures, ..Default::default() })
    }

    pub fn cancel(&self, id: &str) { if let Some(c) = self.live.lock().unwrap().get(id) { c.stop.send_replace(true); } }

    /// Delete output and result. The start mark stays.
    pub fn release(&self, id: &str) {
        if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || self.live.lock().unwrap().contains_key(id) { return }
        if self.path(id, "start").exists() { for kind in ["out", "done", "ps1", "py"] { let _ = fs::remove_file(self.path(id, kind)); } }
    }

    /// Stop everything, before the program ends.
    pub async fn close(&self) {
        let calls: Vec<Arc<Call>> = self.live.lock().unwrap().values().cloned().collect();
        for c in calls { c.stop.send_replace(true); let _ = c.done.subscribe().wait_for(Option::is_some).await; }
        self.lsp.close().await;
        self.browser.close().await;
    }
}

async fn follow(out: &Path, mut offset: u64, mut done: watch::Receiver<Option<Done>>, to: &mpsc::Sender<Result<RunEvent, tonic::Status>>) -> Result<()> {
    loop {
        let end = done.borrow_and_update().clone(); // looked at first: output written before the end is then all there
        if let Ok(mut f) = fs::File::open(out) {
            f.seek(SeekFrom::Start(offset))?;
            let mut buffer = vec![0; 1 << 16];
            loop {
                let n = f.read(&mut buffer)?;
                if n == 0 { break }
                offset += n as u64;
                to.send(Ok(RunEvent { event: Some(Event::Output(buffer[..n].to_vec())) })).await?;
            }
        }
        if let Some(d) = end { return Ok(to.send(Ok(RunEvent { event: Some(Event::Done(d)) })).await?) }
        if to.is_closed() { return Ok(()) }
        let _ = tokio::time::timeout(Duration::from_millis(50), done.changed()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb::{Exec, ReadFile};

    fn exec(id: &str, command: &str) -> RunRequest { RunRequest { call_id: id.into(), op: Some(Op::Exec(Exec { command: command.into(), ..Default::default() })), ..Default::default() } }
    async fn collect(c: &Arc<Calls>, r: RunRequest) -> (String, Done) {
        let (tx, mut rx) = mpsc::channel(8);
        c.run(r, tx).unwrap();
        let mut out = vec![];
        while let Some(e) = rx.recv().await { match e.unwrap().event.unwrap() { Event::Output(b) => out.extend(b), Event::Done(d) => return (String::from_utf8(out).unwrap(), d) } }
        panic!("no result")
    }

    #[tokio::test]
    async fn a_repeated_call_gives_the_same_result_from_any_offset_and_runs_once() {
        let d = tempfile::tempdir().unwrap();
        let calls = Calls::open(d.path(), vec![Allow::Terminal], Default::default(), Browser::start(0, &[]), Desktop::new(String::new())).unwrap();
        let mark = d.path().join("ran");
        let add = if cfg!(windows) { "Add-Content -Value x -Path" } else { "echo x >>" };
        let r = exec("a", &format!("{add} '{}'; echo hello; exit 3", mark.display()));
        for (offset, want) in [(0, "hello\n"), (0, "hello\n"), (2, "llo\n")] {
            let (out, done) = collect(&calls, RunRequest { offset, ..r.clone() }).await;
            assert_eq!((&*out.replace('\r', ""), done.status(), done.exit_code), (want, Status::Ok, 3));
        }
        let again = Calls::open(d.path(), vec![Allow::Terminal], Default::default(), Browser::start(0, &[]), Desktop::new(String::new())).unwrap();
        assert_eq!(collect(&again, r.clone()).await.0.trim_end(), "hello");
        again.release("a");
        assert_eq!(collect(&again, r).await.1.status(), Status::Failed);
        assert_eq!(fs::read_to_string(mark).unwrap().trim_end(), "x");
        assert_eq!(fs::read_to_string(d.path().join("commands.log")).unwrap().lines().count(), 1);
        let program = RunRequest { call_id: "p".into(), op: Some(Op::Exec(Exec { command: "import sys\nprint('\u{3042}', 1 + 1); sys.exit(4)".into(), python: true, ..Default::default() })), ..Default::default() };
        let (out, done) = collect(&again, program).await;
        assert_eq!((out.trim_end(), done.exit_code), ("\u{3042} 2", 4));
    }

    #[tokio::test]
    async fn a_call_cut_off_by_a_restart_is_lost_and_not_run_again() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("calls")).unwrap();
        fs::write(d.path().join("calls/b.start"), "").unwrap();
        let calls = Calls::open(d.path(), vec![Allow::Terminal], Default::default(), Browser::start(0, &[]), Desktop::new(String::new())).unwrap();
        assert_eq!(collect(&calls, exec("b", "echo no")).await, (String::new(), Done { status: Status::Lost.into(), error: collect(&calls, exec("b", "")).await.1.error, ..Default::default() }));
    }

    #[tokio::test]
    async fn only_what_the_machine_allows_runs_and_ids_cannot_name_other_files() {
        let d = tempfile::tempdir().unwrap();
        let calls = Calls::open(d.path(), vec![Allow::Files], Default::default(), Browser::start(0, &[]), Desktop::new(String::new())).unwrap();
        assert!(collect(&calls, exec("c", "echo no")).await.1.error.contains("does not allow Terminal"));
        assert!(calls.run(exec("../c", ""), mpsc::channel(1).0).is_err());
    }

    #[tokio::test]
    async fn part_of_a_file_is_read_with_its_place_in_it() {
        let d = tempfile::tempdir().unwrap();
        let calls = Calls::open(d.path(), vec![Allow::Files], Default::default(), Browser::start(0, &[]), Desktop::new(String::new())).unwrap();
        let path = d.path().join("f").to_string_lossy().into_owned();
        fs::write(&path, "1\r\n2\r\n3").unwrap();
        let (_, done) = collect(&calls, RunRequest { call_id: "d".into(), op: Some(Op::ReadFile(ReadFile { path, first_line: 2, lines: 5 })), ..Default::default() }).await;
        assert_eq!(done.result, Some(Outcome::File(FileText { text: "2\n3\n".into(), first_line: 2, total_lines: 3, encoding: "UTF-8, CRLF".into() })));
    }
}
