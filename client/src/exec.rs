//! Shell commands, with everything they start.
use crate::pb::{Done, Exec, Status};
use anyhow::{Context, Result};
use std::{fs::File, path::Path, process::Stdio, time::Duration};
use tokio::{process::{Child, Command}, sync::watch};

#[cfg(unix)]
fn shell(command: &str) -> Command {
    let mut c = Command::new("bash");
    c.args(["-c", command]);
    quiet(&mut c);
    c
}

/// From a file: given as an argument, a command cannot be long, and PowerShell reports its errors as XML.
/// It holds a table back to find its widths, with all that comes after. `exit` would drop that, so only the code is set.
#[cfg(windows)]
fn shell(script: &Path) -> Command {
    let mut c = Command::new("powershell");
    let run = format!("[Console]::OutputEncoding = $OutputEncoding = [Text.Encoding]::UTF8; $ProgressPreference = 'SilentlyContinue'; . '{}'; if ($null -ne $LASTEXITCODE) {{ $Host.SetShouldExit($LASTEXITCODE) }}", script.display().to_string().replace('\'', "''"));
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &run]);
    quiet(&mut c);
    c
}

/// The form in which PowerShell takes a script as an argument.
pub fn base64_utf16(s: &str) -> String {
    base64::Engine::encode(&base64::prelude::BASE64_STANDARD, s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>())
}

/// Output goes to a file, so a background process that keeps it open does not keep the call open.
pub async fn run(e: &Exec, out: &Path, limit: Duration, mut stop: watch::Receiver<bool>) -> Result<Done> {
    let file = File::create(out)?;
    let cwd = crate::place(&e.cwd, &crate::home());
    let mut command = if e.python {
        let script = out.with_extension("py");
        std::fs::write(&script, &e.command)?;
        let mut c = python().context("there is no Python on this machine")?;
        c.arg("-X").arg("utf8").arg(&script).env("PYTHONUNBUFFERED", "1");
        quiet(&mut c);
        c
    } else {
        #[cfg(unix)]
        { shell(&e.command) }
        #[cfg(windows)]
        {
        let script = out.with_extension("ps1");
        std::fs::write(&script, format!("\u{feff}{}", e.command))?; // the mark says that it is UTF-8
        shell(&script)
        }
    };
    // Some programs, pwsh for one, colour their output even when it goes to a file.
    let mut child = command.current_dir(&cwd).env("PYTHONIOENCODING", "utf-8").env("NO_COLOR", "1")
        .stdin(Stdio::null()).stdout(file.try_clone()?).stderr(file).spawn().with_context(|| format!("cannot start a shell in {}", cwd.display()))?;
    let status = tokio::select! {
        s = child.wait() => return Ok(Done { exit_code: code(s?), ..Default::default() }),
        _ = tokio::time::sleep(limit) => Status::Timeout,
        _ = stop.wait_for(|s| *s) => Status::Cancelled,
    };
    kill(&mut child).await;
    Ok(Done { status: status.into(), exit_code: code(child.wait().await?), ..Default::default() })
}

/// `python` on Windows may be a stand-in that opens the Store, so it comes last and has to show that it runs.
fn python() -> Option<Command> {
    let runs = |p: &str| std::process::Command::new(p).arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    (if cfg!(windows) { ["py", "python3", "python"] } else { ["python3", "python", "py"] }).into_iter().find(|p| runs(p)).map(Command::new)
}

fn code(s: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(n) = std::os::unix::process::ExitStatusExt::signal(&s) { return 128 + n }
    s.code().unwrap_or(-1)
}

/// A program of ours in the background: no window, and a group of its own so that all of it can be ended.
pub fn quiet(c: &mut Command) {
    #[cfg(unix)]
    c.process_group(0);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(unix)]
pub async fn kill(child: &mut Child) {
    let Some(group) = child.id().map(|n| -(n as i32)) else { return };
    // SAFETY: kill takes no pointers. The child is not reaped yet, so its id still names its group.
    unsafe { libc::kill(group, libc::SIGTERM) };
    let left = async { while unsafe { libc::kill(group, 0) } == 0 { let _ = child.try_wait(); tokio::time::sleep(Duration::from_millis(20)).await } };
    if tokio::time::timeout(Duration::from_secs(2), left).await.is_err() { unsafe { libc::kill(group, libc::SIGKILL) }; }
}

#[cfg(windows)]
pub async fn kill(child: &mut Child) {
    let Some(id) = child.id() else { return };
    let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &id.to_string()]).creation_flags(0x0800_0000).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_reach_powershell_unchanged() {
        assert_eq!(base64_utf16("dir"), "ZABpAHIA");
        assert_eq!(base64_utf16("ab"), "YQBiAA==");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_ends_every_process_even_one_that_ignores_it() {
        let d = tempfile::tempdir().unwrap();
        let (tx, rx) = watch::channel(false);
        let e = Exec { command: "trap '' TERM; (trap '' TERM; exec sleep 94.3) & echo $!; wait".into(), cwd: "/".into(), python: false };
        let out = d.path().join("o");
        let run = tokio::spawn({ let out = out.clone(); async move { run(&e, &out, Duration::MAX, rx).await } });
        let pid = loop { let s = std::fs::read_to_string(&out).unwrap_or_default(); if s.ends_with('\n') { break s.trim().parse::<i32>().unwrap() } tokio::time::sleep(Duration::from_millis(10)).await };
        tx.send(true).unwrap();
        assert_eq!(run.await.unwrap().unwrap().status(), Status::Cancelled);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        assert!(state.is_empty() || state.contains(") Z"), "{state}");
    }

    #[tokio::test]
    async fn a_background_process_does_not_keep_the_call_open() {
        let d = tempfile::tempdir().unwrap();
        let background = if cfg!(windows) { "Start-Process -NoNewWindow ping -ArgumentList '-n','8','127.0.0.1'; echo done" } else { "sleep 7 & echo done" };
        let t = std::time::Instant::now();
        let done = run(&Exec { command: background.into(), ..Default::default() }, &d.path().join("o"), Duration::from_secs(20), watch::channel(false).1).await.unwrap();
        assert_eq!(done.status(), Status::Ok);
        assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn japanese_exit_codes_and_time_limits_work_in_powershell() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("o");
        let go = |c: &str, limit| { let (e, out) = (Exec { command: c.into(), ..Default::default() }, out.clone()); async move { run(&e, &out, limit, watch::channel(false).1).await.unwrap() } };
        assert_eq!(go("exit 6", Duration::from_secs(30)).await.exit_code, 6);
        assert_eq!(go("throw 'x'", Duration::from_secs(30)).await.exit_code, 1);
        go(&format!("echo '{}'.Length\necho ok", "あ".repeat(50_000)), Duration::from_secs(30)).await;
        assert!(std::fs::read_to_string(&out).unwrap().trim_end().ends_with("ok"));
        assert_eq!(go("echo 設定; cmd /c exit 5", Duration::from_secs(30)).await.exit_code, 5);
        assert_eq!(std::fs::read_to_string(&out).unwrap().trim_end(), "設定");
        for (last, code) in [("cmd /c exit 7", 7), ("$x = whoami", 0), ("exit 5", 5)] {
            let end = if last.starts_with("exit") { format!("'end'\n{last}") } else { format!("{last}\n'end'") };
            assert_eq!(go(&format!("[pscustomobject]@{{A=1;B=2}} | Select-Object A,B\n{end}"), Duration::from_secs(30)).await.exit_code, code);
            assert!(std::fs::read_to_string(&out).unwrap().trim_end().ends_with("end"), "{last}");
        }
        go("Write-Error 失敗; Get-Item C:/none/x; Write-Warning 注意; cmd /c 'echo 外 1>&2'; Write-Progress x; echo end", Duration::from_secs(30)).await;
        let text = std::fs::read_to_string(&out).unwrap();
        println!("{text}");
        assert!(!text.contains("CLIXML") && !text.contains("<Obj") && text.contains("失敗") && !text.contains("OutputEncoding") && text.contains("C:\\none\\x") && text.contains("注意") && text.trim_end().ends_with("end"), "{text}");
        let done = go("echo partial; ping -n 60 127.0.0.77", Duration::from_secs(4)).await;
        assert_eq!(done.status(), Status::Timeout);
        assert!(std::fs::read_to_string(&out).unwrap().starts_with("partial"));
        let left = std::process::Command::new("powershell").args(["-NoProfile", "-Command", "@(Get-CimInstance Win32_Process -Filter \"Name='PING.EXE'\" | ? CommandLine -like '*127.0.0.77*').Count"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "0");
    }
}
