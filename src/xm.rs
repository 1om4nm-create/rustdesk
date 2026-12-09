//! Xiaoman Bento remote-control build ("小慢远程").
//!
//! Everything that makes this fork different from upstream RustDesk lives here,
//! so the other files only carry small hooks into this module.
//!
//! * The ID server, relay server and public key are fixed (see the constants).
//! * Config and logs never go to %APPDATA%: `XM_RD_DIR`, or `xmdata` next to the
//!   exe (see `hbb_common::config::xm_data_dir`).
//! * `--xm-host`: run the host (被控端) in the background with no window. Only the
//!   one-time password Bento gives (`--pw` or stdin `pw <secret>`) is accepted,
//!   it is gone after one successful login, and there is no accept prompt.
//! * `--xm-ctl --connect <ID> --password <pw>`: open only the remote-desktop
//!   window, no main window; the process exits when that window closes.
//! * Events are written to stdout, one JSON object per line (and appended to
//!   the file in `XM_RD_EVENTS` if set).

use hbb_common::{config, log, password_security};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU8, Ordering};
use std::sync::Mutex;

pub const APP_NAME: &str = "XiaomanRD";
pub const DISPLAY_NAME: &str = "小慢远程";
pub const RENDEZVOUS: &str = "43.165.188.188";
pub const RELAY: &str = "43.165.188.188:21117";
pub const PUB_KEY: &str = "Tt6dApYbxhogHtkRL0KZ68HXXUU+ud6Ywgdca2IQs7U=";

const ROLE_NONE: u8 = 0;
const ROLE_HOST: u8 = 1;
const ROLE_CTL: u8 = 2;
static ROLE: AtomicU8 = AtomicU8::new(ROLE_NONE);

lazy_static::lazy_static! {
    static ref OUT_LOCK: Mutex<()> = Mutex::new(());
}

pub fn is_host() -> bool {
    ROLE.load(Ordering::SeqCst) == ROLE_HOST
}

pub fn is_ctl() -> bool {
    ROLE.load(Ordering::SeqCst) == ROLE_CTL
}

fn role_name() -> &'static str {
    match ROLE.load(Ordering::SeqCst) {
        ROLE_HOST => "host",
        ROLE_CTL => "ctl",
        _ => "other",
    }
}

/// Called at the very start of `core_main`, and again after `load_custom_client`
/// so nothing can override the fixed settings. Idempotent.
pub fn init() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--xm-host") {
        ROLE.store(ROLE_HOST, Ordering::SeqCst);
    } else if args.iter().any(|a| a == "--xm-ctl") {
        ROLE.store(ROLE_CTL, Ordering::SeqCst);
    }
    // Long random passwords whenever RustDesk rotates the one-time password,
    // so after use it can never be guessed.
    password_security::XM_LONG_PASSWORD.store(true, Ordering::SeqCst);

    *config::APP_NAME.write().unwrap() = APP_NAME.to_owned();
    *config::EXE_RENDEZVOUS_SERVER.write().unwrap() = RENDEZVOUS.to_owned();
    *config::PROD_RENDEZVOUS_SERVER.write().unwrap() = RENDEZVOUS.to_owned();

    let mut o = config::OVERWRITE_SETTINGS.write().unwrap();
    for (k, v) in [
        ("custom-rendezvous-server", RENDEZVOUS),
        ("relay-server", RELAY),
        ("key", PUB_KEY),
        ("verification-method", "use-temporary-password"),
        ("approve-mode", "password"),
        ("enable-lan-discovery", "N"),
        ("direct-server", "N"),
        ("allow-auto-update", "N"),
        ("allow-remote-config-modification", "N"),
        ("enable-tunnel", "N"),
        ("enable-terminal", "N"),
        ("enable-remote-restart", "N"),
    ] {
        o.insert(k.to_owned(), v.to_owned());
    }
    drop(o);

    let mut l = config::OVERWRITE_LOCAL_SETTINGS.write().unwrap();
    l.insert("enable-check-update".to_owned(), "N".to_owned());
    drop(l);

    let mut b = config::BUILTIN_SETTINGS.write().unwrap();
    for k in [
        "hide-server-settings",
        "hide-network-settings",
        "hide-proxy-settings",
        "hide-websocket-settings",
        "hide-security-settings",
        "hide-tray",
        "hide-help-cards",
        "hide-powered-by-me",
        "hide-stop-service",
        "hide-account-password-login",
        "disable-change-id",
        "disable-change-permanent-password",
        "disable-unlock-pin",
        "hide-toolbar-switch-sides",
        "hide-toolbar-terminal",
        "hide-toolbar-tcp-tunneling",
        "hide-terminal-menu",
        "hide-tcp-tunneling-menu",
    ] {
        b.insert(k.to_owned(), "Y".to_owned());
    }
    b.insert("display-name".to_owned(), "".to_owned());
    drop(b);

    // New connections fit the remote screen to the window.
    config::DEFAULT_DISPLAY_SETTINGS
        .write()
        .unwrap()
        .insert(config::keys::OPTION_VIEW_STYLE.to_owned(), "adaptive".to_owned());

    if is_ctl() {
        static RESET: std::sync::Once = std::sync::Once::new();
        RESET.call_once(|| {
            reset_ctl_peer();
            #[cfg(windows)]
            embed::start();
        });
    }
}

/// `XM_RD_EMBED=1`: the controller window is laid on top of a Bento pane.
pub fn is_embed() -> bool {
    std::env::var("XM_RD_EMBED").map(|v| v == "1").unwrap_or(false)
}

/// Controller window control over stdin (for Bento):
///   owner <hwnd>       keep the window above this window (Bento's), no taskbar button
///   rect <x> <y> <w> <h>  place it, physical screen pixels
///   show / hide / focus
///   quit               close the session and exit
/// The window is found by itself; `{"ev":"window","hwnd":..}` is emitted once
/// it exists. In embed mode it stays hidden until the first `show`.
#[cfg(windows)]
mod embed {
    use super::{emit, exit_tree, is_embed};
    use serde_json::json;
    use hbb_common::log;
    use std::io::BufRead;
    use std::sync::Mutex;
    use winapi::shared::minwindef::{BOOL, LPARAM, TRUE};
    use winapi::shared::windef::{HWND, RECT};
    use winapi::um::winuser::*;

    #[derive(Default)]
    struct St {
        hwnd: isize,
        owner: isize,
        rect: Option<(i32, i32, i32, i32)>,
        shown: bool,
        styled: bool,
    }

    lazy_static::lazy_static! {
        static ref ST: Mutex<St> = Mutex::new(St::default());
    }

    unsafe extern "system" fn enum_cb(h: HWND, lp: LPARAM) -> BOOL {
        let best = &mut *(lp as *mut (isize, i64, bool));
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(h, &mut pid);
        if pid != std::process::id() || IsWindowVisible(h) == 0 {
            return TRUE;
        }
        // Only the remote-desktop window (its title is "<peer> - 小慢远程"),
        // never the hidden main window that may flash up at start.
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if best.2 && !title.contains(super::DISPLAY_NAME) {
            return TRUE;
        }
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(h, &mut r);
        let area = ((r.right - r.left) as i64) * ((r.bottom - r.top) as i64);
        if area > 200 * 150 && area > best.1 {
            best.0 = h as isize;
            best.1 = area;
        }
        TRUE
    }

    /// `strict`: only a window titled like the remote window.
    fn find(strict: bool) -> isize {
        let mut best: (isize, i64, bool) = (0, 0, strict);
        unsafe {
            EnumWindows(Some(enum_cb), &mut best as *mut _ as LPARAM);
        }
        best.0
    }

    /// Apply everything we know to the window. Call with the lock held.
    fn apply(st: &mut St) {
        if st.hwnd == 0 {
            return;
        }
        let h = st.hwnd as HWND;
        unsafe {
            if IsWindow(h) == 0 {
                st.hwnd = 0;
                st.styled = false;
                return;
            }
            if is_embed() && !st.styled {
                ShowWindow(h, SW_HIDE);
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                let ex = (ex & !(WS_EX_APPWINDOW as isize)) | WS_EX_TOOLWINDOW as isize;
                SetWindowLongPtrW(h, GWL_EXSTYLE, ex);
                st.styled = true;
            }
            if st.owner != 0 {
                SetWindowLongPtrW(h, GWLP_HWNDPARENT, st.owner);
            }
            if st.shown && st.owner != 0 {
                // Keep it right above its owner (re-owning after creation does
                // not reorder it by itself), without jumping over other apps.
                let o = st.owner as HWND;
                let above = GetWindow(o, GW_HWNDPREV);
                if above != h {
                    let after = if above.is_null() { HWND_TOP } else { above };
                    SetWindowPos(
                        h,
                        after,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
            }
            if st.shown {
                if IsZoomed(h) != 0 || IsIconic(h) != 0 {
                    ShowWindow(h, SW_RESTORE);
                } else if IsWindowVisible(h) == 0 {
                    ShowWindow(h, SW_SHOWNOACTIVATE);
                }
            } else if is_embed() {
                ShowWindow(h, SW_HIDE);
            }
            if let Some((x, y, w, hh)) = st.rect {
                SetWindowPos(
                    h,
                    std::ptr::null_mut(),
                    x,
                    y,
                    w.max(1),
                    hh.max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }
    }

    pub fn start() {
        // Find the remote window (polling: Flutter creates it a little later,
        // and it is recreated if the session window is rebuilt).
        let t0 = std::time::Instant::now();
        std::thread::spawn(move || loop {
            {
                let mut st = ST.lock().unwrap();
                let alive = st.hwnd != 0 && unsafe { IsWindow(st.hwnd as HWND) } != 0;
                if alive && is_embed() {
                    // Flutter may show / move / maximize the window by itself
                    // (on connect, on fullscreen toggles): put it back.
                    let h = st.hwnd as HWND;
                    let drift = unsafe {
                        let vis = IsWindowVisible(h) != 0;
                        let mut r: RECT = std::mem::zeroed();
                        GetWindowRect(h, &mut r);
                        let moved = match st.rect {
                            Some((x, y, w, hh)) => {
                                r.left != x || r.top != y || r.right - r.left != w.max(1)
                                    || r.bottom - r.top != hh.max(1)
                            }
                            None => false,
                        };
                        // Bento minimized / hidden: Windows hides owned windows
                        // with it, leave that alone.
                        let o = st.owner as HWND;
                        let owner_ok =
                            st.owner == 0 || (IsWindowVisible(o) != 0 && IsIconic(o) == 0);
                        owner_ok
                            && (vis != st.shown
                                || (st.shown
                                    && (moved || IsZoomed(h) != 0 || IsIconic(h) != 0)))
                    };
                    if drift {
                        apply(&mut st);
                    }
                }
                if !alive {
                    st.hwnd = 0;
                    st.styled = false;
                    // After 10 s with no title match, take the biggest visible
                    // window of this process instead.
                    let h = find(t0.elapsed().as_secs() < 10);
                    if h != 0 {
                        st.hwnd = h;
                        apply(&mut st);
                        drop(st);
                        emit("window", json!({ "hwnd": h as i64, "embed": is_embed() }));
                        log::info!("xm: remote window {:#x}", h);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        });
        if !super::stdin_attached() {
            return;
        }
        std::thread::spawn(|| {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                let line = line.trim().trim_start_matches('\u{feff}').trim().to_owned();
                let mut it = line.split_whitespace();
                let cmd = it.next().unwrap_or("");
                let nums: Vec<i64> = it.filter_map(|s| s.parse().ok()).collect();
                let mut st = ST.lock().unwrap();
                match cmd {
                    "" => continue,
                    "owner" if nums.len() == 1 => st.owner = nums[0] as isize,
                    "rect" if nums.len() == 4 => {
                        st.rect = Some((
                            nums[0] as i32,
                            nums[1] as i32,
                            nums[2] as i32,
                            nums[3] as i32,
                        ))
                    }
                    "show" => st.shown = true,
                    "hide" => st.shown = false,
                    "focus" => {
                        st.shown = true;
                        apply(&mut st);
                        if st.hwnd != 0 {
                            unsafe { SetForegroundWindow(st.hwnd as HWND) };
                        }
                        continue;
                    }
                    "quit" | "exit" => {
                        drop(st);
                        emit("exit", json!({ "reason": "quit" }));
                        exit_tree(0);
                    }
                    _ => {
                        drop(st);
                        emit("error", json!({ "error": "unknown_command", "cmd": cmd }));
                        continue;
                    }
                }
                apply(&mut st);
            }
            emit("exit", json!({ "reason": "stdin_closed" }));
            exit_tree(0);
        });
    }
}

/// Write one event line to stdout (and `XM_RD_EVENTS` if set).
pub fn emit(ev: &str, extra: Value) {
    let mut obj = json!({
        "ev": ev,
        "role": role_name(),
        "pid": std::process::id(),
        "t": hbb_common::get_time(),
    });
    if let (Some(m), Value::Object(e)) = (obj.as_object_mut(), extra) {
        for (k, v) in e {
            m.insert(k, v);
        }
    }
    let line = obj.to_string();
    log::info!("xm event: {}", line);
    let _g = OUT_LOCK.lock().unwrap();
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}", line);
    let _ = out.flush();
    if let Ok(p) = std::env::var("XM_RD_EVENTS") {
        if !p.trim().is_empty() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p.trim())
            {
                let _ = writeln!(f, "{}", line);
            }
        }
    }
}

fn random_password() -> String {
    config::Config::get_auto_password(32)
}

/// Set the one-time password the host accepts. Empty = lock (random, unknown).
pub fn set_password(pw: &str) {
    let pw = pw.trim();
    if pw.is_empty() {
        *password_security::TEMPORARY_PASSWORD.write().unwrap() = random_password();
        emit("pw_cleared", json!({}));
    } else {
        *password_security::TEMPORARY_PASSWORD.write().unwrap() = pw.to_owned();
        emit("pw_set", json!({}));
    }
}

/// Windows: the rectangle the cursor is confined to (ClipCursor by some app,
/// e.g. a game), or None when it can move over the whole virtual screen.
#[cfg(windows)]
fn cursor_clip() -> Option<[i32; 4]> {
    use winapi::shared::windef::RECT;
    use winapi::um::winuser::{
        GetClipCursor, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        if GetClipCursor(&mut r) == 0 {
            return None;
        }
        let (x, y) = (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        );
        let (w, h) = (
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        );
        if r.left <= x && r.top <= y && r.right >= x + w && r.bottom >= y + h {
            None
        } else {
            Some([r.left, r.top, r.right, r.bottom])
        }
    }
}

static LAST_MOVE_CHECK: AtomicI64 = AtomicI64::new(0);

/// Host: at most once a second, 50 ms after an absolute move, see whether the
/// cursor really went where the controller asked. If not, report it (with the
/// cursor clip rectangle and the foreground program).
#[cfg(windows)]
fn check_move(x: i32, y: i32) {
    let now = hbb_common::get_time();
    if now - LAST_MOVE_CHECK.load(Ordering::Relaxed) < 1000 {
        return;
    }
    LAST_MOVE_CHECK.store(now, Ordering::Relaxed);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        use winapi::shared::windef::POINT;
        use winapi::um::winuser::{GetCursorPos, GetForegroundWindow};
        let mut pt = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut pt) } == 0 {
            return;
        }
        if (pt.x - x).abs() <= 2 && (pt.y - y).abs() <= 2 {
            return;
        }
        let fg = unsafe { window_info(GetForegroundWindow()) };
        emit(
            "cursor_off",
            json!({
                "sent_pos": [x, y], "cursor": [pt.x, pt.y], "clip": cursor_clip(),
                "foreground": fg,
            }),
        );
    });
}

/// Host: while someone is connected, report when the cursor gets confined
/// to part of the screen (and by which foreground program), since then the
/// controller cannot reach the rest of the screen.
fn start_clip_watch() {
    #[cfg(windows)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            std::thread::spawn(|| {
                let mut last: Option<[i32; 4]> = None;
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    let c = cursor_clip();
                    if c != last {
                        last = c;
                        let fg = unsafe {
                            window_info(winapi::um::winuser::GetForegroundWindow())
                        };
                        emit(
                            "cursor_clip",
                            json!({
                                "clip": c,
                                "screen": [
                                    unsafe { winapi::um::winuser::GetSystemMetrics(78) },
                                    unsafe { winapi::um::winuser::GetSystemMetrics(79) }
                                ],
                                "foreground": fg,
                            }),
                        );
                    }
                }
            });
        });
    }
}

/// Host: a controller logged in (password is already rotated by the caller).
pub fn on_host_login(peer_id: &str, peer_name: &str, conn_id: i32, kind: &str) {
    start_clip_watch();
    emit(
        "connected",
        json!({ "peer_id": peer_id, "peer_name": peer_name, "conn": conn_id, "kind": kind }),
    );
    emit("pw_used", json!({}));
}

/// Host: a controller connection ended.
pub fn on_host_close(peer_id: &str, conn_id: i32, reason: &str, was_authorized: bool) {
    if was_authorized {
        emit(
            "disconnected",
            json!({ "peer_id": peer_id, "conn": conn_id, "reason": reason }),
        );
    }
}

/// Host: a login attempt with a wrong password.
pub fn on_host_bad_password(peer_id: &str) {
    emit("bad_password", json!({ "peer_id": peer_id }));
}

/// Kill this process together with its children (the hidden `--cm` helper).
pub fn exit_tree(code: i32) -> ! {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &std::process::id().to_string()])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    std::process::exit(code);
}

#[cfg(windows)]
fn stdin_attached() -> bool {
    use std::os::windows::io::AsRawHandle;
    let h = std::io::stdin().as_raw_handle();
    !h.is_null() && h as isize != -1
}

#[cfg(not(windows))]
fn stdin_attached() -> bool {
    true
}

fn stdin_loop() {
    if !stdin_attached() {
        log::info!("xm: no stdin, not watching it");
        return;
    }
    std::thread::spawn(|| {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            // .NET writers put a UTF-8 BOM before the first line.
            let line = line.trim().trim_start_matches('\u{feff}').trim().to_owned();
            if line.is_empty() {
                continue;
            }
            let (cmd, rest) = match line.split_once(' ') {
                Some((c, r)) => (c.to_owned(), r.trim().to_owned()),
                None => (line.clone(), String::new()),
            };
            match cmd.as_str() {
                "pw" => set_password(&rest),
                "lock" => set_password(""),
                "status" => emit_status(),
                "quit" | "exit" => {
                    emit("exit", json!({ "reason": "quit" }));
                    exit_tree(0);
                }
                _ => emit("error", json!({ "error": "unknown_command", "cmd": cmd })),
            }
        }
        // Bento closed our stdin (or died): stop hosting.
        emit("exit", json!({ "reason": "stdin_closed" }));
        exit_tree(0);
    });
}

fn emit_status() {
    emit(
        "status",
        json!({
            "id": config::Config::get_id(),
            "online": config::Config::get_key_confirmed(),
            "server": RENDEZVOUS,
        }),
    );
}

/// `--xm-host [--pw <secret>]`: background host, never returns.
pub fn host_main(args: &[String]) {
    ROLE.store(ROLE_HOST, Ordering::SeqCst);
    // Start locked; Bento gives the real one-time password.
    *password_security::TEMPORARY_PASSWORD.write().unwrap() = random_password();
    let pw = args
        .iter()
        .position(|a| a == "--pw")
        .and_then(|i| args.get(i + 1).cloned())
        .or_else(|| std::env::var("XM_RD_PW").ok())
        .unwrap_or_default();
    #[cfg(windows)]
    let dir = config::xm_data_dir()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_default();
    #[cfg(not(windows))]
    let dir = String::new();
    emit(
        "started",
        json!({
            "id": config::Config::get_id(),
            "version": crate::VERSION,
            "dir": dir,
            "server": RENDEZVOUS,
        }),
    );
    if !pw.trim().is_empty() {
        set_password(&pw);
    }
    stdin_loop();
    // Watch ID / online state and report changes.
    std::thread::spawn(|| {
        let mut last_id = String::new();
        let mut last_online: Option<bool> = None;
        loop {
            let id = config::Config::get_id();
            if !id.is_empty() && id != last_id {
                last_id = id.clone();
                emit("id", json!({ "id": id }));
            }
            let online = config::Config::get_key_confirmed();
            if last_online != Some(online) {
                last_online = Some(online);
                emit(
                    if online { "online" } else { "offline" },
                    json!({ "id": last_id }),
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
    crate::start_server(true, false);
    // start_server only returns when hosting could not start (e.g. another
    // `--xm-host` already owns the IPC pipe).
    emit("error", json!({ "error": "host_start_failed" }));
    emit("exit", json!({ "reason": "host_start_failed" }));
    exit_tree(2);
}

// ---------------------------------------------------------------------------
// Input diagnostics: both sides count mouse events and report them every 10 s
// (only when something changed), so a "clicks do nothing" report can be told
// apart: never sent (controller), never arrived, or arrived but Windows dropped
// it (elevated target window, UAC, ...). The host also reports, for each
// button press, which window is in front / under the cursor and whether that
// process is elevated while we are not.
// ---------------------------------------------------------------------------

static IN_MOVE: AtomicU32 = AtomicU32::new(0);
static IN_DOWN: AtomicU32 = AtomicU32::new(0);
static IN_UP: AtomicU32 = AtomicU32::new(0);
static IN_WHEEL: AtomicU32 = AtomicU32::new(0);
static IN_OTHER: AtomicU32 = AtomicU32::new(0);
static IN_BLOCKED: AtomicU32 = AtomicU32::new(0);
static IN_KEY: AtomicU32 = AtomicU32::new(0);
static AU_RX: AtomicU32 = AtomicU32::new(0);
static AU_FRAMES: AtomicU32 = AtomicU32::new(0);
static AU_SILENT: AtomicU32 = AtomicU32::new(0);
static AU_PEAK: AtomicU32 = AtomicU32::new(0);

lazy_static::lazy_static! {
    static ref AU_OUT: Mutex<String> = Mutex::new(String::new());
}

/// Controller: an audio frame arrived from the host.
pub fn note_audio_rx() {
    if is_ctl() {
        start_stats();
        AU_RX.fetch_add(1, Ordering::Relaxed);
    }
}

/// Host: audio samples being sent. Controller: samples decoded for playback.
pub fn note_audio(samples: &[f32]) {
    if !is_host() && !is_ctl() {
        return;
    }
    start_stats();
    AU_FRAMES.fetch_add(1, Ordering::Relaxed);
    let peak = samples.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak < 0.0005 {
        AU_SILENT.fetch_add(1, Ordering::Relaxed);
    }
    // keep the max (positive floats order like their bit patterns)
    AU_PEAK.fetch_max(peak.to_bits(), Ordering::Relaxed);
}

/// Controller: remote sound now plays on this device.
pub fn set_audio_out(name: &str) {
    *AU_OUT.lock().unwrap() = name.to_owned();
    on_ctl_event(
        "audio_out",
        json!({ "device": name, "asked": audio_out_wanted() }),
    );
}

/// Controller: playback device asked for by Bento (`XM_RD_AUDIO_OUT`, part
/// of the device name), if any.
pub fn audio_out_wanted() -> Option<String> {
    std::env::var("XM_RD_AUDIO_OUT")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}
static LAST_CLICK_REPORT: AtomicI64 = AtomicI64::new(0);
static STATS_ONCE: std::sync::Once = std::sync::Once::new();

fn start_stats() {
    STATS_ONCE.call_once(|| {
        std::thread::spawn(|| {
            let mut last = [0u32; 7];
            let mut last_au = [0u32; 3];
            loop {
                std::thread::sleep(std::time::Duration::from_secs(10));
                let now = [
                    IN_MOVE.load(Ordering::Relaxed),
                    IN_DOWN.load(Ordering::Relaxed),
                    IN_UP.load(Ordering::Relaxed),
                    IN_WHEEL.load(Ordering::Relaxed),
                    IN_OTHER.load(Ordering::Relaxed),
                    IN_BLOCKED.load(Ordering::Relaxed),
                    IN_KEY.load(Ordering::Relaxed),
                ];
                let au = [
                    AU_RX.load(Ordering::Relaxed),
                    AU_FRAMES.load(Ordering::Relaxed),
                    AU_SILENT.load(Ordering::Relaxed),
                ];
                if au != last_au {
                    let peak = f32::from_bits(AU_PEAK.swap(0, Ordering::Relaxed));
                    emit(
                        "audio_stats",
                        json!({
                            // ctl: rx = frames received, frames = decoded & sent to the
                            // speaker; host: frames = encoded and sent
                            "rx": au[0], "frames": au[1], "silent": au[2],
                            "peak_10s": (peak * 1000.0).round() / 1000.0,
                            "out": AU_OUT.lock().unwrap().clone(),
                        }),
                    );
                    last_au = au;
                }
                if now != last {
                    last = now;
                    emit(
                        "input_stats",
                        json!({
                            "move": now[0], "down": now[1], "up": now[2],
                            "wheel": now[3], "other": now[4], "blocked": now[5],
                            "key": now[6],
                        }),
                    );
                }
            }
        });
    });
}

fn count_mouse(mask: i32) {
    start_stats();
    let c = match mask & 0x7 {
        0 | 5 => &IN_MOVE,
        1 => &IN_DOWN,
        2 => &IN_UP,
        3 | 4 => &IN_WHEEL,
        _ => &IN_OTHER,
    };
    c.fetch_add(1, Ordering::Relaxed);
}

/// Host: a keyboard event arrived (`allowed` false = dropped, no permission).
pub fn on_host_key(allowed: bool) {
    if !is_host() {
        return;
    }
    start_stats();
    IN_KEY.fetch_add(1, Ordering::Relaxed);
    if !allowed {
        IN_BLOCKED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Controller: a keyboard event is being sent to the host.
pub fn note_ctl_key() {
    if is_ctl() {
        start_stats();
        IN_KEY.fetch_add(1, Ordering::Relaxed);
    }
}

/// Controller: a mouse event is being sent to the host.
pub fn note_ctl_mouse(mask: i32) {
    if is_ctl() {
        count_mouse(mask);
    }
}

#[cfg(windows)]
fn window_info(hwnd: winapi::shared::windef::HWND) -> Value {
    use winapi::um::winuser::{GetAncestor, GetWindowThreadProcessId, GA_ROOT};
    unsafe {
        if hwnd.is_null() {
            return Value::Null;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let w = if root.is_null() { hwnd } else { root };
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(w, &mut pid);
        if pid == 0 {
            return Value::Null;
        }
        let exe = crate::platform::windows::get_process_executable_path(pid)
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        let elevated = crate::platform::windows::is_elevated(Some(pid)).ok();
        json!({ "pid": pid, "exe": exe, "elevated": elevated })
    }
}

/// Host: a mouse event arrived from the controller. `allowed` = the
/// connection may control input (false = it is dropped before injection).
pub fn on_host_mouse(mask: i32, x: i32, y: i32, allowed: bool) {
    if !is_host() {
        return;
    }
    count_mouse(mask);
    if !allowed {
        IN_BLOCKED.fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(windows)]
    if mask & 0x7 == 0 && allowed {
        check_move(x, y);
    }
    if mask & 0x7 != 1 {
        return;
    }
    // At most two detailed reports per second.
    let now = hbb_common::get_time();
    let prev = LAST_CLICK_REPORT.load(Ordering::Relaxed);
    if now - prev < 500 {
        return;
    }
    LAST_CLICK_REPORT.store(now, Ordering::Relaxed);
    let button = match mask >> 3 {
        1 => "left",
        2 => "right",
        4 => "middle",
        _ => "other",
    };
    #[cfg(windows)]
    {
        use winapi::shared::windef::POINT;
        use winapi::um::winuser::{GetCursorPos, GetForegroundWindow, WindowFromPoint};
        let (fg, under, cursor) = unsafe {
            let fg = window_info(GetForegroundWindow());
            let mut pt = POINT { x: 0, y: 0 };
            let (under, cursor) = if GetCursorPos(&mut pt) != 0 {
                (window_info(WindowFromPoint(pt)), json!([pt.x, pt.y]))
            } else {
                (Value::Null, Value::Null)
            };
            (fg, under, cursor)
        };
        let me_elevated = crate::platform::windows::is_elevated(None).ok();
        let uac = crate::platform::windows::is_process_consent_running().ok();
        let left = button == "left" && allowed;
        // The press is injected right after this hook returns. Look 40 ms later
        // whether Windows really sees the button down: if not, something below
        // us (a low-level hook, anti-cheat, UIPI) threw the injected input away.
        std::thread::spawn(move || {
            let mut pressed: Option<bool> = None;
            if left {
                std::thread::sleep(std::time::Duration::from_millis(40));
                use winapi::um::winuser::{
                    GetAsyncKeyState, GetSystemMetrics, SM_SWAPBUTTON, VK_LBUTTON, VK_RBUTTON,
                };
                unsafe {
                    let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
                        VK_RBUTTON
                    } else {
                        VK_LBUTTON
                    };
                    pressed = Some((GetAsyncKeyState(vk) as u16 & 0x8000) != 0);
                }
            }
            emit(
                "click",
                json!({
                    "button": button, "allowed": allowed, "self_elevated": me_elevated,
                    "uac": uac, "foreground": fg, "under_cursor": under,
                    "cursor": cursor, "sent_pos": [x, y], "clip": cursor_clip(),
                    "pressed_after_40ms": pressed,
                }),
            );
        });
    }
    #[cfg(not(windows))]
    emit("click", json!({ "button": button, "allowed": allowed }));
}

static LAST_INJECT_ERR: AtomicI64 = AtomicI64::new(0);

/// Host: Windows refused an injected input (SendInput returned 0).
pub fn on_inject_error(what: &str, err: &str) {
    if !is_host() {
        return;
    }
    let now = hbb_common::get_time();
    if now - LAST_INJECT_ERR.load(Ordering::Relaxed) < 2000 {
        return;
    }
    LAST_INJECT_ERR.store(now, Ordering::Relaxed);
    emit("inject_error", json!({ "what": what, "error": err }));
}

/// Controller: before the session starts, make every connection open the
/// same way: fit to window, full control (a "view only" toggled in an earlier
/// session is saved per host ID and would otherwise stick forever).
fn reset_ctl_peer() {
    let args: Vec<String> = std::env::args().collect();
    let Some(id) = args
        .iter()
        .position(|a| a == "--connect")
        .and_then(|i| args.get(i + 1).cloned())
    else {
        return;
    };
    if id.is_empty() || id.starts_with('-') {
        return;
    }
    let mut pc = config::PeerConfig::load(&id);
    pc.view_style = "adaptive".to_owned();
    pc.view_only.v = false;
    pc.show_my_cursor.v = false;
    pc.store(&id);
    log::info!("xm: peer {} reset to adaptive / full control", id);
}

/// Controller: remote session state worth telling Bento about.
pub fn on_ctl_event(ev: &str, extra: Value) {
    if is_ctl() {
        emit(ev, extra);
    }
}

/// Controller: the remote window was closed, so the whole process goes.
pub fn on_ctl_session_closed() {
    if !is_ctl() {
        return;
    }
    emit("closed", json!({}));
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(800));
        emit("exit", json!({ "reason": "window_closed" }));
        exit_tree(0);
    });
}
