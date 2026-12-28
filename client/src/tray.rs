//! The icon in the notification area of Windows: in colour while connected, grey while not.
use std::{ffi::OsStr, mem::{size_of, zeroed}, os::windows::ffi::OsStrExt, path::Path, process::{Command, Stdio}, ptr::null, sync::{Arc, OnceLock, atomic::{AtomicBool, Ordering}}};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM}, Globalization::GetUserDefaultUILanguage, System::LibraryLoader::GetModuleHandleW,
    UI::{Shell::{IsUserAnAdmin, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW}, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, PartialEq)]
pub enum Wish { Quit, Restart }

const CALLBACK: u32 = WM_APP + 1;
const LOG: usize = 1;
const RESTART: usize = 2;
const QUIT: usize = 3;

struct Tray { core: String, log: Vec<u16>, connected: Arc<AtomicBool>, wish: mpsc::UnboundedSender<Wish>, icons: [usize; 2], restarted: u32 }
static TRAY: OnceLock<Tray> = OnceLock::new();

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> { s.as_ref().encode_wide().chain([0]).collect() }

fn say(japanese: &'static str, english: &'static str) -> &'static str {
    // SAFETY: takes nothing and only reads a setting.
    if unsafe { GetUserDefaultUILanguage() } & 0x3ff == 0x11 { japanese } else { english }
}

/// Start again without a console window, or as administrator. Whoever called should end.
pub fn relaunch(home: &Path, admin: bool) -> std::io::Result<()> {
    let me = std::env::current_exe()?;
    // SAFETY: the strings end with 0 and outlive the calls.
    unsafe {
        if admin && IsUserAnAdmin() == 0 {
            // Windows starts nothing from the Startup folder that demands to be administrator, so it is asked for here.
            let arguments = wide(format!("--home \"{}\" tray --here", home.display()));
            let r = ShellExecuteW(std::ptr::null_mut(), wide("runas").as_ptr(), wide(&me).as_ptr(), arguments.as_ptr(), null(), SW_HIDE);
            return if r as usize > 32 { Ok(()) } else { Err(std::io::Error::other("not allowed to run as administrator")) };
        }
    }
    // Not without any console, but with a hidden one: terminals and the programs in them need it.
    let mut c = Command::new(me);
    c.arg("--home").arg(home).args(["tray", "--here"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // CREATE_NO_WINDOW
    c.spawn().map(|_| ())
}

/// Show the icon until the program ends. What the user chooses in its menu comes from the receiver.
pub fn show(core: String, log: &Path, connected: Arc<AtomicBool>) -> mpsc::UnboundedReceiver<Wish> {
    let (wish, wishes) = mpsc::unbounded_channel();
    let log = wide(log);
    std::thread::spawn(move || {
        // SAFETY: all pointers are to data that outlives the calls; the window belongs to this thread, which serves its messages.
        unsafe {
            let icon = |png: &[u8]| CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x30000, 0, 0, LR_DEFAULTCOLOR) as usize;
            let icons = [icon(include_bytes!("../windows/waiting.png")), icon(include_bytes!("../windows/connected.png"))];
            let restarted = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            let _ = TRAY.set(Tray { core, log, connected, wish, icons, restarted });
            let class = wide("HermodTray");
            let instance = GetModuleHandleW(null());
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(on_message), hInstance: instance, lpszClassName: class.as_ptr(), ..zeroed() });
            // Not a message-only window: those are not told when the taskbar starts anew.
            let window = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), instance, null());
            if window.is_null() { tracing::error!("no icon: {}", std::io::Error::last_os_error()); return }
            // The taskbar has fewer rights than an administrator, and must reach us anyway.
            ChangeWindowMessageFilterEx(window, restarted, MSGFLT_ALLOW, std::ptr::null_mut());
            SetTimer(window, 1, 1000, None);
            let mut m = zeroed();
            while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 { TranslateMessage(&m); DispatchMessageW(&m); }
        }
    });
    wishes
}

fn state(t: &Tray) -> String { format!("Hermod {}: {}", t.core, if t.connected.load(Ordering::Relaxed) { say("接続中", "connected") } else { say("未接続（再接続を待っています）", "not connected, trying again") }) }

/// What the icon shows now: 0 for no icon, 1 for grey, 2 for coloured. Only the thread of the window uses it.
static SHOWN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

unsafe extern "system" fn on_message(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: Windows calls this with the window made above, on its thread.
    unsafe {
        let Some(t) = TRAY.get() else { return DefWindowProcW(window, message, w, l) };
        match message {
            WM_TIMER => draw(window, t),
            CALLBACK if matches!(l as u32 & 0xffff, WM_RBUTTONUP | WM_LBUTTONUP) => menu(window, t),
            WM_COMMAND => match w & 0xffff {
                LOG => { ShellExecuteW(std::ptr::null_mut(), wide("open").as_ptr(), t.log.as_ptr(), null(), null(), SW_SHOWNORMAL); }
                choice @ (RESTART | QUIT) => {
                    Shell_NotifyIconW(NIM_DELETE, &data(window));
                    KillTimer(window, 1);
                    let _ = t.wish.send(if choice == QUIT { Wish::Quit } else { Wish::Restart });
                }
                _ => {}
            },
            _ if message == t.restarted => { SHOWN.store(0, Ordering::Relaxed); draw(window, t) }
            _ => return DefWindowProcW(window, message, w, l),
        }
        0
    }
}

fn data(window: HWND) -> NOTIFYICONDATAW {
    // SAFETY: a plain C structure, valid when zero.
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: window, uID: 1, ..unsafe { zeroed() } }
}

fn draw(window: HWND, t: &Tray) {
    let (shown, now) = (SHOWN.load(Ordering::Relaxed), 1 + t.connected.load(Ordering::Relaxed) as u8);
    if shown == now { return }
    let mut d = data(window);
    (d.uFlags, d.uCallbackMessage, d.hIcon) = (NIF_ICON | NIF_MESSAGE | NIF_TIP, CALLBACK, t.icons[now as usize - 1] as _);
    let text = wide(state(t));
    let n = text.len().min(d.szTip.len() - 1);
    d.szTip[..n].copy_from_slice(&text[..n]);
    // SAFETY: d is complete. It fails while there is no taskbar yet, as right after signing in; the timer tries again.
    if unsafe { Shell_NotifyIconW(if shown == 0 { NIM_ADD } else { NIM_MODIFY }, &d) } != 0 {
        if shown == 0 { tracing::info!("the icon is shown") }
        SHOWN.store(now, Ordering::Relaxed);
    } else {
        SHOWN.store(0, Ordering::Relaxed);
    }
}

unsafe fn menu(window: HWND, t: &Tray) {
    // SAFETY: as in on_message; the strings outlive the calls.
    unsafe {
        let m = CreatePopupMenu();
        AppendMenuW(m, MF_STRING | MF_GRAYED, 0, wide(state(t)).as_ptr());
        AppendMenuW(m, MF_SEPARATOR, 0, null());
        for (id, text) in [(LOG, say("ログを開く", "Open the log")), (RESTART, say("再起動", "Restart")), (QUIT, say("終了", "Quit"))] { AppendMenuW(m, MF_STRING, id, wide(text).as_ptr()); }
        let mut p = POINT { x: 0, y: 0 };
        GetCursorPos(&mut p);
        SetForegroundWindow(window); // else the menu stays when the user clicks elsewhere
        TrackPopupMenu(m, TPM_RIGHTBUTTON, p.x, p.y, 0, window, null());
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(m);
    }
}
