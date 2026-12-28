//! Interactive terminals. They live here, not in the connection, so a UI that reloads finds its terminal as it was.
use crate::pb::{Attach, Size, TerminalInput, TerminalOutput, terminal_input::Input, terminal_output::Output};
use anyhow::{Context, Result, bail, ensure};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use regex::bytes::Regex;
use std::{collections::{HashMap, VecDeque}, io::{Read, Write}, sync::{Arc, LazyLock, Mutex, mpsc as threads}, thread, time::Duration};
use tokio::sync::{broadcast, mpsc, watch};
use tonic::Status;

/// Shown again to whoever attaches.
const RECENT: usize = 256 << 10;
/// A terminal that nobody looks at for this long is ended.
const ALONE: Duration = Duration::from_secs(12 * 3600);
const MAX: usize = 32;

#[derive(Default)]
pub struct Terminals(Mutex<HashMap<String, Arc<Terminal>>>);

struct Terminal {
    keys: threads::Sender<Vec<u8>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    screen: Mutex<(VecDeque<u8>, broadcast::Sender<Vec<u8>>)>,
    ended: watch::Sender<Option<i32>>,
}

fn pty_size(s: Option<Size>) -> PtySize {
    let at_least = |n: u32, otherwise: u16| if n == 0 { otherwise } else { n.min(1000) as u16 };
    let s = s.unwrap_or_default();
    PtySize { cols: at_least(s.columns, 80), rows: at_least(s.rows, 24), pixel_width: 0, pixel_height: 0 }
}

/// Programs ask the terminal things, such as where the cursor is, and it answers as if typed. A question shown
/// again would be answered again, into whatever runs by then.
fn without_questions(screen: &[u8]) -> Vec<u8> {
    static QUESTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)\x1b\[[?>=]?[0-9;]*[nc]|\x1b\[\??[0-9;]*\$p|\x1b\[>[0-9]*q|\x1b\][0-9;]*;\?(?:\x07|\x1b\\)").unwrap());
    QUESTION.replace_all(screen, &b""[..]).into_owned()
}

impl Terminals {
    /// Attach to a terminal and serve it until either side leaves.
    pub async fn serve(self: &Arc<Self>, mut input: impl tokio_stream::Stream<Item = Result<TerminalInput, Status>> + Unpin, to: mpsc::Sender<Result<TerminalOutput, Status>>) -> Result<()> {
        use tokio_stream::StreamExt;
        let Some(Ok(TerminalInput { input: Some(Input::Attach(a)) })) = input.next().await else { bail!("the first input must attach") };
        let t = self.find_or_start(&a)?;
        let (recent, mut live) = { let s = t.screen.lock().unwrap(); (without_questions(&s.0.iter().copied().collect::<Vec<u8>>()), s.1.subscribe()) };
        t.resize(a.size);
        let mut ended = t.ended.subscribe();
        let screen = |b| Ok(TerminalOutput { output: Some(Output::Screen(b)) });
        if !recent.is_empty() { to.send(screen(recent)).await? }
        loop {
            tokio::select! {
                biased;
                shown = live.recv() => match shown {
                    Ok(b) => to.send(screen(b)).await?,
                    Err(_) => bail!("too slow; attach again"),
                },
                code = async { ended.wait_for(Option::is_some).await.ok().and_then(|c| *c).unwrap_or(-1) } => {
                    while let Ok(b) = live.try_recv() { to.send(screen(b)).await? }
                    to.send(Ok(TerminalOutput { output: Some(Output::Ended(code)) })).await?;
                    return Ok(());
                }
                got = input.next() => match got {
                    Some(Ok(TerminalInput { input: Some(i) })) => match i {
                        Input::Keys(k) => { let _ = t.keys.send(k); }
                        Input::Size(s) => t.resize(Some(s)),
                        Input::Close(_) => t.kill(),
                        Input::Attach(_) => bail!("already attached"),
                    },
                    _ => return Ok(()),
                },
            }
        }
    }

    fn find_or_start(self: &Arc<Self>, a: &Attach) -> Result<Arc<Terminal>> {
        ensure!(!a.id.is_empty() && a.id.len() <= 64, "a terminal needs an id of up to 64 characters");
        let mut all = self.0.lock().unwrap();
        if let Some(t) = all.get(&a.id) { return Ok(t.clone()) }
        ensure!(all.len() < MAX, "{MAX} terminals are open; close one first");

        let pair = native_pty_system().openpty(pty_size(a.size))?;
        let mut command = if cfg!(windows) {
            let mut c = CommandBuilder::new("powershell.exe");
            c.arg("-NoLogo");
            c
        } else {
            let mut c = CommandBuilder::new(std::env::var("SHELL").unwrap_or_else(|_| "bash".into()));
            c.arg("-l");
            c.env("TERM", "xterm-256color");
            c
        };
        let cwd = crate::place(&a.cwd, &crate::home());
        ensure!(cwd.is_dir(), "{} is not a folder", cwd.display());
        command.cwd(&cwd);
        let mut child = pair.slave.spawn_command(command).context("cannot start a shell")?;
        drop(pair.slave);
        let (mut reader, mut writer) = (pair.master.try_clone_reader()?, pair.master.take_writer()?);
        let (keys, typed) = threads::channel::<Vec<u8>>();
        let t = Arc::new(Terminal { keys, killer: Mutex::new(child.clone_killer()), master: Mutex::new(Some(pair.master)), screen: Mutex::new((VecDeque::new(), broadcast::channel(1024).0)), ended: watch::channel(None).0 });
        all.insert(a.id.clone(), t.clone());

        thread::spawn(move || { for k in typed { if writer.write_all(&k).and_then(|_| writer.flush()).is_err() { break } } });
        let (read_all, done_reading) = threads::channel::<()>();
        let shown = t.clone();
        thread::spawn(move || {
            let mut b = [0; 1 << 14];
            while let Ok(n @ 1..) = reader.read(&mut b) {
                let mut s = shown.screen.lock().unwrap();
                s.0.extend(&b[..n]);
                let extra = s.0.len().saturating_sub(RECENT);
                s.0.drain(..extra);
                let _ = s.1.send(b[..n].to_vec());
            }
            drop(read_all);
        });
        let (all, id, over) = (self.clone(), a.id.clone(), t.clone());
        thread::spawn(move || {
            let code = child.wait().map_or(-1, |s| s.exit_code() as i32);
            // On Windows the output only ends when the terminal is taken down; elsewhere a process left behind can hold it.
            let _ = done_reading.recv_timeout(Duration::from_millis(300));
            over.master.lock().unwrap().take();
            let _ = done_reading.recv_timeout(Duration::from_millis(300));
            all.0.lock().unwrap().remove(&id);
            over.ended.send_replace(Some(code));
        });
        let alone = Arc::downgrade(&t);
        thread::spawn(move || {
            let mut unseen = Duration::ZERO;
            let step = Duration::from_secs(60);
            loop {
                thread::sleep(step);
                let Some(t) = alone.upgrade() else { return };
                if t.ended.borrow().is_some() { return }
                unseen = if t.screen.lock().unwrap().1.receiver_count() > 0 { Duration::ZERO } else { unseen + step };
                if unseen >= ALONE { t.kill(); return }
            }
        });
        Ok(t)
    }

    pub fn close(&self) { for t in self.0.lock().unwrap().values() { t.kill() } }
}

impl Terminal {
    fn resize(&self, s: Option<Size>) { if let (Some(m), Some(_)) = (&*self.master.lock().unwrap(), &s) { let _ = m.resize(pty_size(s)); } }
    fn kill(&self) { let _ = self.killer.lock().unwrap().kill(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_stream::wrappers::ReceiverStream;

    struct Ui { to: mpsc::Sender<Result<TerminalInput, Status>>, from: mpsc::Receiver<Result<TerminalOutput, Status>>, seen: String }
    impl Ui {
        async fn attach(all: &Arc<Terminals>, id: &str) -> Ui {
            let ((to, input), (output, from)) = (mpsc::channel(8), mpsc::channel(64));
            let all = all.clone();
            tokio::spawn(async move { let _ = all.serve(ReceiverStream::new(input), output).await; });
            let ui = Ui { to, from, seen: String::new() };
            ui.send(Input::Attach(Attach { id: id.into(), cwd: String::new(), size: Some(Size { columns: 200, rows: 30 }) })).await;
            ui
        }
        async fn send(&self, i: Input) { self.to.send(Ok(TerminalInput { input: Some(i) })).await.unwrap() }
        /// Wait for `text`, or for the end when it is empty. Answers what a real terminal is asked for at the start.
        async fn until(&mut self, text: &str) -> Option<i32> {
            let go = async {
                loop {
                    if !text.is_empty() && self.seen.contains(text) { return None }
                    match self.from.recv().await.expect("still attached").unwrap().output.unwrap() {
                        Output::Screen(b) => {
                            let s = String::from_utf8_lossy(&b).into_owned();
                            if s.contains("\x1b[6n") { self.send(Input::Keys(b"\x1b[1;1R".to_vec())).await }
                            self.seen += &s;
                        }
                        Output::Ended(c) => return Some(c),
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(30), go).await.ok().unwrap_or_else(|| panic!("no {text:?} in {:?}", self.seen))
        }
    }

    #[test]
    fn questions_are_not_shown_again_but_colours_and_titles_are() {
        assert_eq!(without_questions("a\x1b[6n\x1b[c\x1b[>0c\x1b[?2026$p\x1b]11;?\x07\x1b[1;31m値\x1b]0;title?\x07\x1b[2;1H".as_bytes()), "a\x1b[1;31m値\x1b]0;title?\x07\x1b[2;1H".as_bytes());
    }

    #[tokio::test]
    async fn a_terminal_outlives_its_viewer_and_reports_its_end() {
        let all = Arc::new(Terminals::default());
        let mut a = Ui::attach(&all, "t").await;
        a.send(Input::Keys(b"echo first-one\r".to_vec())).await;
        a.until("first-").await;
        drop(a);
        let mut b = Ui::attach(&all, "t").await;
        b.until("first-").await; // from before it attached
        let sum = if cfg!(windows) { "echo \"sum=$(40+2)\"\r" } else { "echo sum=$((40+2))\r" };
        b.send(Input::Keys(sum.into())).await;
        b.until("sum=42").await;
        b.send(Input::Keys(b"exit 7\r".to_vec())).await;
        assert_eq!(b.until("").await, Some(7));
        assert!(all.0.lock().unwrap().is_empty());
        let mut c = Ui::attach(&all, "t").await; // the id starts a new one
        c.send(Input::Close(crate::pb::Empty {})).await;
        assert!(c.until("").await.is_some());
    }
}
