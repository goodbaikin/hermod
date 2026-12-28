//! The windows of this machine, through [cua-driver](https://github.com/trycua/cua), which must be installed and
//! running (`cua-driver serve`) in the session of the user.
use crate::{exec, pb::{Desktop as Request, Picture, Screen, Window, desktop::Action}, picture};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use serde_json::{Value, json};
use regex::Regex;
use std::{process::Stdio, sync::LazyLock, time::Duration};
use tokio::{process::Command, sync::Mutex, time::{sleep, timeout}};

const ANSWER: Duration = Duration::from_secs(30);
/// For a window to show what an action did.
const SETTLE: Duration = Duration::from_millis(500);
/// Long side of the picture. Models scale larger ones down anyway, and then miss where they click.
const PICTURE: u32 = 1568;
const SHOWN: usize = 20_000;
const SESSION: &str = "hermod";

/// One user of the mouse at a time.
pub struct Desktop { driver: String, turn: Mutex<()> }

impl Desktop {
    pub fn new(driver: String) -> Self { Desktop { driver, turn: Mutex::new(()) } }

    pub async fn act(&self, r: &Request) -> Result<(Screen, Vec<Picture>)> {
        let action = r.action.as_ref().context("this client is too old for that action")?;
        let _turn = self.turn.lock().await;
        let windows = self.windows().await?;
        if let Action::Windows(_) = action { return Ok((Screen { windows: windows.into_iter().map(|w| w.1).collect(), ..Default::default() }, vec![])) }
        let (pid, window) = windows.into_iter().find(|w| w.1.id == r.window).with_context(|| format!("there is no window {}; list the windows again", r.window))?;

        let mut notes = vec![];
        if !matches!(action, Action::Look(_)) {
            let (tool, mut a) = input(action)?;
            match (&*r.element, r.x, r.y) {
                ("", None, None) => ensure!(!matches!(action, Action::Click(_)), "a click needs an element or x and y"),
                ("", Some(x), Some(y)) => (a["x"], a["y"]) = (json!(x), json!(y)),
                (e, None, None) => a["element_token"] = json!(token(e)?),
                _ => bail!("give an element or both x and y"),
            }
            (a["pid"], a["window_id"], a["delivery_mode"]) = (json!(pid), json!(window.id), json!(if r.background { "background" } else { "foreground" }));
            let did = self.call(tool, a).await?;
            // The window is shown afterwards, so only what it may not show is worth a word.
            if let Some(e) = did["effect"].as_str().filter(|e| !["confirmed", "unverifiable"].contains(e)) { notes.push(format!("{e}: {}", did["summary"].as_str().unwrap_or_default())) }
            sleep(SETTLE).await;
        }
        let state = match self.call("get_window_state", json!({"pid": pid, "window_id": window.id, "max_image_dimension": PICTURE, "timeout_ms": 5000})).await {
            Ok(s) => s,
            // It is done, whatever became of the window.
            Err(e) if !matches!(action, Action::Look(_)) => { notes.push(format!("done, but the window cannot be seen now: {e:#}")); return Ok((Screen { window: Some(window), notes, ..Default::default() }, vec![])) }
            Err(e) => return Err(e),
        };
        let mut pictures = vec![];
        match state["screenshot_png_b64"].as_str().filter(|s| !s.is_empty() && state["screenshot_frame_valid"] != false) {
            Some(p) => pictures.push(picture::new(base64::prelude::BASE64_STANDARD.decode(p)?)?),
            None => notes.push(format!("no picture: {}", state["screenshot_error"].as_str().unwrap_or("the driver gave none"))),
        }
        if state["truncated"] == true { notes.push("not all elements are listed".into()) }
        let mut text = numbered(state["tree_markdown"].as_str().unwrap_or_default(), state["snapshot_id"].as_str().unwrap_or_default());
        if text.len() > SHOWN { text.truncate(text.floor_char_boundary(SHOWN)); notes.push("the list of elements is cut; use the picture for the rest".into()) }
        Ok((Screen { window: Some(Window { title: state["window_title"].as_str().map_or(window.title.clone(), String::from), ..window }), text, notes, ..Default::default() }, pictures))
    }

    async fn windows(&self) -> Result<Vec<(i64, Window)>> {
        let v = self.call("list_windows", json!({})).await?;
        let mut all: Vec<&Value> = v["windows"].as_array().context("the driver lists no windows")?.iter().filter(|w| !w["title"].as_str().unwrap_or_default().starts_with("Cua.AgentCursorOverlay")).collect();
        all.sort_by_key(|w| std::cmp::Reverse(w["z_index"].as_i64())); // the front one first
        let size = |w: &Value, k: &str| w["bounds"][k].as_f64().unwrap_or(0.0) as u32;
        Ok(all.iter().map(|w| (w["pid"].as_i64().unwrap_or(0), Window { id: w["window_id"].as_i64().unwrap_or(0), title: w["title"].as_str().unwrap_or_default().into(), app: w["app_name"].as_str().unwrap_or_default().into(),
            width: size(w, "width"), height: size(w, "height"), minimized: w["minimized"] == true || w["is_on_screen"] == false })).collect())
    }

    async fn call(&self, tool: &str, mut a: Value) -> Result<Value> {
        a["session"] = json!(SESSION);
        match self.once(tool, &a).await {
            // Refused before anything was done, so it can be sent again.
            Err(e) if e.to_string().contains("has ended") => { self.once("start_session", &json!({"session": SESSION})).await?; self.once(tool, &a).await }
            r => r,
        }
    }

    async fn once(&self, tool: &str, a: &Value) -> Result<Value> {
        let mut c = Command::new(&self.driver);
        c.args(["call", tool, &a.to_string()]).stdin(Stdio::null()).kill_on_drop(true);
        exec::quiet(&mut c);
        let out = timeout(ANSWER, c.output()).await.map_err(|_| anyhow!("the driver of the desktop did not answer; look before you try again"))?
            .with_context(|| format!("the driver of the desktop, {}, does not start", self.driver))?;
        let said = String::from_utf8_lossy(&out.stdout);
        let v = serde_json::from_str::<Value>(&said).unwrap_or_default();
        if out.status.success() && v.is_object() { return Ok(v) }
        let complaint = String::from_utf8_lossy(&out.stderr);
        let why = v["refusal"]["message"].as_str().or(v["error"].as_str()).or(v["message"].as_str()).unwrap_or(if complaint.trim().is_empty() { &said } else { &complaint });
        bail!("{}", why.trim().chars().take(500).collect::<String>())
    }
}

/// The driver's tool for an action, and what it needs besides the place.
fn input(action: &Action) -> Result<(&'static str, Value)> {
    Ok(match action {
        Action::Click(c) => ("click", json!({"button": if c.button.is_empty() { "left" } else { &c.button }, "count": c.count.max(1)})),
        Action::Type(t) => {
            ensure!(t.len() <= 8000, "too long to type; put it into a file, or type it in parts");
            ("type_text", json!({"text": t}))
        }
        Action::Key(k) => {
            // The names of the browser tool work here too.
            let mut keys: Vec<String> = k.split('+').map(|k| match k.trim().to_lowercase().as_str() {
                "enter" => "return".into(), "esc" => "escape".into(), "control" => "ctrl".into(), "meta" | "command" => "win".into(), k => k.strip_prefix("arrow").unwrap_or(k).into(),
            }).collect();
            ensure!(keys.iter().all(|k| !k.is_empty()), "there is no key {k}");
            if keys.len() == 1 { ("press_key", json!({"key": keys.remove(0)})) } else { ("hotkey", json!({"keys": keys})) }
        }
        Action::Scroll(s) => ("scroll", json!({"direction": s.direction, "amount": s.amount.clamp(1, 50)})),
        Action::Windows(_) | Action::Look(_) => bail!("not an input"),
    })
}

/// "3:12" for the driver's "s00000003:12".
fn token(element: &str) -> Result<String> {
    let (shown, n) = element.split_once(':').and_then(|(s, n)| Some((u32::from_str_radix(s, 16).ok()?, n.parse::<u32>().ok()?))).with_context(|| format!("{element} is not an element; they look like 3:12"))?;
    Ok(format!("s{shown:08x}:{n}"))
}

/// The driver's list, with numbers that say when it was made: "[12]" becomes "[3:12]".
fn numbered(list: &str, snapshot: &str) -> String {
    static ACTIONS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\[)actions=\[[a-z_, ]*\]| actions=\[[a-z_, ]*\]").unwrap());
    let shown = snapshot.strip_prefix('s').map_or(snapshot, |s| s.trim_start_matches('0'));
    list.lines().filter(|l| !l.trim().is_empty()).map(|l| {
        let at = l.len() - l.trim_start().len();
        let l = match l[at..].strip_prefix("- [") {
            Some(rest) if rest.split(']').next().is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) => format!("{}- [{shown}:{rest}", &l[..at]),
            _ => l.into(),
        };
        // What can be done with an element is plain from its kind.
        ACTIONS.replace(&l, "$1").replace(" []", "") + "\n"
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb::{Click, Empty};

    #[test]
    fn element_numbers_carry_the_time_they_were_shown() {
        assert_eq!(numbered("- frame = \"[1] x\"\n    - [12] button \"[3]\" [actions=[click,set_value]] @(1,2)\n- [2] Edit [value=\"v\" id=7 actions=[set_value]]\n\n  - [ab] x\n", "s0000001f"), "- frame = \"[1] x\"\n    - [1f:12] button \"[3]\" @(1,2)\n- [1f:2] Edit [value=\"v\" id=7]\n  - [ab] x\n");
        assert_eq!(token("1f:12").unwrap(), "s0000001f:12");
        assert!(token("12").is_err() && token("a:b").is_err());
    }

    #[test]
    fn keys_have_the_names_the_driver_knows() {
        assert_eq!(input(&Action::Key("Control+Shift+ArrowDown".into())).unwrap(), ("hotkey", json!({"keys": ["ctrl", "shift", "down"]})));
        assert_eq!(input(&Action::Key("Enter".into())).unwrap(), ("press_key", json!({"key": "return"})));
        assert!(input(&Action::Key("ctrl+".into())).is_err());
    }

    /// A driver that has one window, forgets its session once, and refuses an old element.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_ended_session_is_started_again_and_refusals_are_passed_on() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let driver = d.path().join("driver");
        std::fs::write(&driver, r#"#!/bin/bash
cd "$(dirname "$0")"; echo "$2 $3" >> log
case $2 in
  start_session) touch started; echo '{"active": true}';;
  *) [ -e started ] || { echo "{\"refusal\": {\"message\": \"session 'hermod' has ended\"}}"; exit 1; } ;;&
  list_windows) echo '{"windows": [{"window_id": 5, "pid": 9, "title": "W", "z_index": 0}, {"window_id": 6, "pid": 1, "title": "Cua.AgentCursorOverlay.default"}]}';;
  click) echo '{"refusal": {"message": "element_token is stale"}}'; exit 1;;
  press_key) echo '{"effect": "unverifiable"}';;
  get_window_state) echo '{"snapshot_id": "s00000002", "tree_markdown": "- [0] button", "window_title": "New"}';;
esac
"#).unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
        let desk = Desktop::new(driver.to_string_lossy().into());
        let act = async |r: Request| desk.act(&r).await;
        assert_eq!(act(Request { action: Some(Action::Windows(Empty {})), ..Default::default() }).await.unwrap().0.windows.len(), 1);
        let click = Action::Click(Click::default());
        assert!(act(Request { window: 5, element: "1:0".into(), action: Some(click.clone()), ..Default::default() }).await.unwrap_err().to_string().contains("stale"));
        assert!(act(Request { window: 5, action: Some(click), ..Default::default() }).await.unwrap_err().to_string().contains("needs an element"));
        assert!(act(Request { window: 7, action: Some(Action::Look(Empty {})), ..Default::default() }).await.unwrap_err().to_string().contains("no window 7"));
        let (s, pictures) = act(Request { window: 5, action: Some(Action::Key("Enter".into())), ..Default::default() }).await.unwrap();
        assert_eq!((s.text.as_str(), s.window.unwrap().title.as_str(), pictures.len(), s.notes.len()), ("- [2:0] button\n", "New", 0, 1));
        let log = std::fs::read_to_string(d.path().join("log")).unwrap();
        assert_eq!((log.matches("start_session").count(), log.matches("click").count()), (1, 1));
        assert!(log.contains(r#""delivery_mode":"foreground""#));
    }
}
