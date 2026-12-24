//! Screen capture and input injection on Wayland through xdg-desktop-portal.
//!
//! xdotool only reaches X11 clients and silent screenshots are refused on Wayland, so one
//! RemoteDesktop + ScreenCast portal session provides both. The desktop user approves it once
//! in the system dialog; the portal's restore token then reopens it without asking again.
//! The session is closed after a short idle period, so the screen is not shared permanently.

use dbus::arg::{OwnedFd, PropMap, RefArg, Variant};
use dbus::blocking::{LocalConnection, Proxy};
use dbus::message::MatchRule;
use dbus::Path;
use std::cell::{Cell, RefCell};
use std::os::fd::{FromRawFd, IntoRawFd};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

const DEST: &str = "org.freedesktop.portal.Desktop";
const OBJECT: &str = "/org/freedesktop/portal/desktop";
const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// The user needs time to read and answer the approval dialog.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_CLOSE: Duration = Duration::from_secs(120);

/// After the user leaves remote interaction off, don't ask again for this long.
const ASK_AGAIN: Duration = Duration::from_secs(60);

const KEYBOARD_AND_POINTER: u32 = 1 | 2;
const SOURCE_MONITOR: u32 = 1;
const PERSIST_UNTIL_REVOKED: u32 = 2;

pub const BTN_LEFT: i32 = 0x110;
pub const BTN_RIGHT: i32 = 0x111;

pub enum Request {
    Screenshot,
    Click { x: i32, y: i32, button: i32, count: u32 },
    Drag { from: (i32, i32), to: (i32, i32) },
    Type(String),
    Key(String),
    /// Positive scrolls down.
    Scroll(i32),
}

pub enum Reply {
    Done,
    Png(Vec<u8>),
}

type Job = (Request, mpsc::Sender<Result<Reply, String>>);

pub fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").map(|v| v == "wayland").unwrap_or(false)
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Run one request on the portal worker thread, starting it when needed.
pub fn run(request: Request) -> Result<Reply, String> {
    static WORKER: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);

    let (reply_tx, reply_rx) = mpsc::channel();
    {
        let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
        let mut job = (request, reply_tx);
        if let Some(tx) = worker.as_ref() {
            match tx.send(job) {
                Ok(()) => return wait(reply_rx, worker),
                Err(mpsc::SendError(returned)) => job = returned,
            }
        }
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::spawn(move || worker_loop(rx));
        tx.send(job).map_err(|_| "portal worker did not start".to_string())?;
        *worker = Some(tx);
        return wait(reply_rx, worker);
    }

    fn wait<G>(rx: mpsc::Receiver<Result<Reply, String>>, guard: G) -> Result<Reply, String> {
        drop(guard);
        rx.recv_timeout(CONSENT_TIMEOUT + Duration::from_secs(20))
            .map_err(|_| "the desktop portal did not answer".to_string())?
    }
}

fn worker_loop(rx: mpsc::Receiver<Job>) {
    let mut session: Option<Session> = None;
    // Outlives sessions: the phone may click on a screenshot taken before one was reopened.
    let mut shot = None;
    let mut refused: Option<Instant> = None;
    loop {
        let (request, reply) = match rx.recv_timeout(IDLE_CLOSE) {
            Ok(job) => job,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                session = None;
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        // The user may have stopped sharing from the system indicator.
        if session.as_ref().map(|s| s.is_closed()).unwrap_or(false) {
            session = None;
        }
        if session.is_none() {
            match Session::open(load_token()) {
                Ok(s) => session = Some(s),
                Err(e) => {
                    let _ = reply.send(Err(e));
                    continue;
                }
            }
        }
        // Sharing the screen without remote interaction is enough to look, not to click or type.
        let needs_control = !matches!(request, Request::Screenshot);
        if needs_control && !session.as_ref().map(|s| s.can_control).unwrap_or(false) {
            let asked_recently = refused.map(|t| t.elapsed() < ASK_AGAIN).unwrap_or(false);
            // The saved approval covers viewing only, so show the dialog again.
            let reopened = if asked_recently { Err(NO_CONTROL.to_string()) } else { Session::open(None) };
            let error = match reopened {
                Ok(s) => {
                    let allowed = s.can_control;
                    session = Some(s);
                    if allowed { None } else { Some(NO_CONTROL.to_string()) }
                }
                Err(e) => Some(e),
            };
            if let Some(e) = error {
                if !asked_recently {
                    refused = Some(Instant::now());
                }
                let _ = reply.send(Err(e));
                continue;
            }
            refused = None;
        }
        let active = session.as_mut().expect("session just opened");
        active.shot = shot;
        let result = active.handle(request);
        shot = active.shot;
        if result.is_err() {
            session = None;
        }
        let _ = reply.send(result);
    }
}

const NO_CONTROL: &str = "Allow Remote Interaction is off in the desktop's sharing dialog, so I can only look";

struct Session {
    conn: LocalConnection,
    /// The user allowed keyboard and pointer input, not just viewing.
    can_control: bool,
    handle: Path<'static>,
    node: u32,
    /// Logical stream size: the coordinate space of absolute pointer motion.
    size: Option<(f64, f64)>,
    /// Pixel size of the last screenshot: the coordinate space the phone uses.
    shot: Option<(f64, f64)>,
    closed: Rc<Cell<bool>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let p = self.conn.with_proxy(DEST, self.handle.clone(), CALL_TIMEOUT);
        let _: Result<(), _> = p.method_call("org.freedesktop.portal.Session", "Close", ());
    }
}

fn opt<T: RefArg + 'static>(map: &mut PropMap, key: &str, value: T) {
    map.insert(key.to_string(), Variant(Box::new(value)));
}

fn unique() -> String {
    format!("socklink_{}", uuid::Uuid::new_v4().simple())
}

/// Every integer found below `arg`, in order; flattens variants, structs and arrays.
fn integers(arg: &dyn RefArg, out: &mut Vec<i64>) {
    if let Some(n) = arg.as_i64() {
        out.push(n);
    } else if let Some(items) = arg.as_iter() {
        items.for_each(|item| integers(item, out));
    }
}

/// Finds the value stored under `key` in a nested a{sv}.
fn find_value(arg: &dyn RefArg, key: &str) -> Option<Vec<i64>> {
    let mut items = arg.as_iter()?;
    while let Some(item) = items.next() {
        if item.as_str() == Some(key) {
            let mut out = Vec::new();
            integers(items.next()?, &mut out);
            return Some(out);
        }
        if let Some(found) = find_value(item, key) {
            return Some(found);
        }
    }
    None
}

impl Session {
    /// With a `restore` token from an earlier approval the dialog is skipped.
    fn open(restore: Option<String>) -> Result<Self, String> {
        let conn = LocalConnection::new_session().map_err(|e| format!("no session bus: {e}"))?;

        let mut o = PropMap::new();
        opt(&mut o, "session_handle_token", unique());
        let created = request(&conn, CALL_TIMEOUT, |p, token| {
            opt(&mut o, "handle_token", token);
            p.method_call(REMOTE, "CreateSession", (o,)).map(|r: (Path<'static>,)| r.0)
        })?;
        let handle = created
            .get("session_handle")
            .and_then(|v| v.0.as_str())
            .and_then(|s| Path::new(s.to_string()).ok())
            .ok_or("the portal returned no session")?;

        let closed = Rc::new(Cell::new(false));
        {
            let closed = closed.clone();
            let rule = MatchRule::new_signal("org.freedesktop.portal.Session", "Closed")
                .with_path(handle.clone());
            conn.add_match(rule, move |_: (), _, _| {
                closed.set(true);
                true
            })
            .map_err(|e| e.to_string())?;
        }

        // Owns the session from here on, so every early return closes it.
        let mut session = Session { conn, can_control: false, handle, node: 0, size: None, shot: None, closed };
        let handle = session.handle.clone();

        let mut o = PropMap::new();
        opt(&mut o, "types", KEYBOARD_AND_POINTER);
        opt(&mut o, "persist_mode", PERSIST_UNTIL_REVOKED);
        if let Some(token) = restore {
            opt(&mut o, "restore_token", token);
        }
        request(&session.conn, CALL_TIMEOUT, |p, token| {
            opt(&mut o, "handle_token", token);
            p.method_call(REMOTE, "SelectDevices", (handle.clone(), o)).map(|r: (Path<'static>,)| r.0)
        })?;

        let mut o = PropMap::new();
        opt(&mut o, "types", SOURCE_MONITOR);
        opt(&mut o, "multiple", false);
        request(&session.conn, CALL_TIMEOUT, |p, token| {
            opt(&mut o, "handle_token", token);
            p.method_call(CAST, "SelectSources", (handle.clone(), o)).map(|r: (Path<'static>,)| r.0)
        })?;

        let started = request(&session.conn, CONSENT_TIMEOUT, |p, token| {
            let mut o = PropMap::new();
            opt(&mut o, "handle_token", token);
            p.method_call(REMOTE, "Start", (handle.clone(), "", o)).map(|r: (Path<'static>,)| r.0)
        })?;

        if let Some(token) = started.get("restore_token").and_then(|v| v.0.as_str()) {
            save_token(token);
        }
        let mut devices = Vec::new();
        if let Some(v) = started.get("devices") {
            integers(&v.0, &mut devices);
        }
        session.can_control =
            devices.first().copied().unwrap_or(0) as u32 & KEYBOARD_AND_POINTER == KEYBOARD_AND_POINTER;
        let streams = started.get("streams").ok_or("no screen was shared")?;
        let mut numbers = Vec::new();
        integers(&streams.0, &mut numbers);
        session.node = *numbers.first().ok_or("no screen was shared")? as u32;
        session.size = find_value(&streams.0, "size")
            .filter(|s| s.len() == 2 && s[0] > 0 && s[1] > 0)
            .map(|s| (s[0] as f64, s[1] as f64));
        Ok(session)
    }

    fn is_closed(&self) -> bool {
        while let Ok(true) = self.conn.process(Duration::ZERO) {}
        self.closed.get()
    }

    fn handle(&mut self, request: Request) -> Result<Reply, String> {
        match request {
            Request::Screenshot => {
                let png = self.capture()?;
                self.shot = png_size(&png);
                return Ok(Reply::Png(png));
            }
            Request::Click { x, y, button, count } => {
                self.move_to(x, y)?;
                for i in 0..count {
                    if i > 0 {
                        pause(80);
                    }
                    self.button(button, true)?;
                    pause(30);
                    self.button(button, false)?;
                }
            }
            Request::Drag { from, to } => {
                self.move_to(from.0, from.1)?;
                self.button(BTN_LEFT, true)?;
                const STEPS: i32 = 12;
                let moved = (1..=STEPS).try_for_each(|i| {
                    pause(16);
                    self.move_to(
                        from.0 + (to.0 - from.0) * i / STEPS,
                        from.1 + (to.1 - from.1) * i / STEPS,
                    )
                });
                // Never leave the button held down.
                self.button(BTN_LEFT, false)?;
                moved?;
            }
            Request::Type(text) => {
                for c in text.chars() {
                    self.chord(&[char_keysym(c)])?;
                    pause(6);
                }
            }
            Request::Key(spec) => {
                let keys = parse_chord(&spec).ok_or_else(|| format!("unknown key '{spec}'"))?;
                self.chord(&keys)?;
            }
            Request::Scroll(steps) => {
                for _ in 0..steps.abs() {
                    self.notify("NotifyPointerAxisDiscrete", (self.handle.clone(), PropMap::new(), 0u32, steps.signum()))?;
                    pause(15);
                }
            }
        }
        Ok(Reply::Done)
    }

    fn notify<A: dbus::arg::AppendAll>(&self, method: &str, args: A) -> Result<(), String> {
        let p = self.conn.with_proxy(DEST, OBJECT, CALL_TIMEOUT);
        p.method_call(REMOTE, method, args).map_err(|e| format!("{method}: {e}"))
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), String> {
        let (x, y) = to_stream((x as f64, y as f64), self.shot, self.size);
        self.notify(
            "NotifyPointerMotionAbsolute",
            (self.handle.clone(), PropMap::new(), self.node, x, y),
        )?;
        pause(40);
        Ok(())
    }

    fn button(&self, button: i32, down: bool) -> Result<(), String> {
        self.notify("NotifyPointerButton", (self.handle.clone(), PropMap::new(), button, down as u32))
    }

    /// Press all keys in order, then release them in reverse, even when a press fails.
    fn chord(&self, keys: &[i32]) -> Result<(), String> {
        let key = |sym: i32, down: bool| {
            self.notify("NotifyKeyboardKeysym", (self.handle.clone(), PropMap::new(), sym, down as u32))
        };
        let pressed = keys.iter().try_for_each(|k| key(*k, true));
        pause(10);
        let released = keys.iter().rev().map(|k| key(*k, false)).fold(Ok(()), |a, r| a.and(r));
        pressed.and(released)
    }

    /// One frame from the shared monitor, as PNG.
    fn capture(&self) -> Result<Vec<u8>, String> {
        let p = self.conn.with_proxy(DEST, OBJECT, CALL_TIMEOUT);
        let (fd,): (OwnedFd,) = p
            .method_call(CAST, "OpenPipeWireRemote", (self.handle.clone(), PropMap::new()))
            .map_err(|e| format!("OpenPipeWireRemote: {e}"))?;
        // SAFETY: `into_raw_fd` hands over sole ownership of a valid descriptor.
        let remote = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd.into_raw_fd()) };
        // The PipeWire connection is passed to GStreamer as its stdin (fd 0).
        let out = Command::new("timeout")
            .args(["8", "gst-launch-1.0", "-q", "pipewiresrc", "fd=0"])
            .arg(format!("path={}", self.node))
            .args(["num-buffers=1", "always-copy=true", "!", "videoconvert", "!", "pngenc", "!", "fdsink", "fd=1"])
            .stdin(Stdio::from(remote))
            .output()
            .map_err(|e| format!("gst-launch-1.0: {e}"))?;
        if png_size(&out.stdout).is_none() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("screen capture failed: {}", err.trim().chars().take(300).collect::<String>()));
        }
        Ok(out.stdout)
    }
}

/// Calls a portal method and waits for the `Response` signal of the request it creates.
fn request(
    conn: &LocalConnection,
    timeout: Duration,
    call: impl FnOnce(&Proxy<&LocalConnection>, String) -> Result<Path<'static>, dbus::Error>,
) -> Result<PropMap, String> {
    let token = unique();
    let sender = conn.unique_name().trim_start_matches(':').replace('.', "_");
    // Subscribe before calling: the response can arrive before the method returns.
    let path = Path::new(format!("{OBJECT}/request/{sender}/{token}"))?;
    let response: Rc<RefCell<Option<(u32, PropMap)>>> = Rc::default();
    let slot = response.clone();
    let rule = MatchRule::new_signal("org.freedesktop.portal.Request", "Response").with_path(path);
    let matcher = conn
        .add_match(rule, move |r: (u32, PropMap), _, _| {
            *slot.borrow_mut() = Some(r);
            true
        })
        .map_err(|e| e.to_string())?;

    let proxy = conn.with_proxy(DEST, OBJECT, CALL_TIMEOUT);
    let called = call(&proxy, token);
    let deadline = Instant::now() + timeout;
    let mut result = called.map(|_| ()).map_err(|e| format!("desktop portal: {e}"));
    while result.is_ok() && response.borrow().is_none() {
        if Instant::now() >= deadline {
            result = Err("nobody answered the approval dialog on the desktop".to_string());
        } else if let Err(e) = conn.process(Duration::from_millis(200)) {
            result = Err(e.to_string());
        }
    }
    let _ = conn.remove_match(matcher);
    result?;
    let answer = response.borrow_mut().take();
    match answer {
        Some((0, results)) => Ok(results),
        Some((1, _)) => Err("the request was declined on the desktop".to_string()),
        _ => Err("the desktop portal ended the request".to_string()),
    }
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn png_size(png: &[u8]) -> Option<(f64, f64)> {
    if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let n = |i: usize| u32::from_be_bytes([png[i], png[i + 1], png[i + 2], png[i + 3]]) as f64;
    Some((n(16), n(20)))
}

/// Screenshot pixels → logical stream coordinates (they differ under display scaling),
/// clamped because the portal rejects points outside the stream.
fn to_stream(p: (f64, f64), shot: Option<(f64, f64)>, size: Option<(f64, f64)>) -> (f64, f64) {
    let Some((w, h)) = size else { return (p.0.max(0.0), p.1.max(0.0)) };
    let (sw, sh) = shot.unwrap_or((w, h));
    ((p.0 * w / sw).clamp(0.0, w - 1.0), (p.1 * h / sh).clamp(0.0, h - 1.0))
}

fn char_keysym(c: char) -> i32 {
    match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        c if (' '..='~').contains(&c) || ('\u{a0}'..='\u{ff}').contains(&c) => c as i32,
        c => 0x0100_0000 | c as i32,
    }
}

/// `ctrl+shift+t`, `Enter`, `alt+F4` … → X11 keysyms. None for an unknown key.
fn parse_chord(spec: &str) -> Option<Vec<i32>> {
    spec.split('+')
        .map(|part| {
            Some(match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => 0xffe3,
                "shift" => 0xffe1,
                "alt" | "option" => 0xffe9,
                "super" | "meta" | "win" | "cmd" => 0xffeb,
                "enter" | "return" => 0xff0d,
                "escape" | "esc" => 0xff1b,
                "tab" => 0xff09,
                "backspace" => 0xff08,
                "delete" | "del" => 0xffff,
                "insert" => 0xff63,
                "home" => 0xff50,
                "end" => 0xff57,
                "left" | "arrowleft" => 0xff51,
                "up" | "arrowup" => 0xff52,
                "right" | "arrowright" => 0xff53,
                "down" | "arrowdown" => 0xff54,
                "pageup" | "page_up" | "pgup" => 0xff55,
                "pagedown" | "page_down" | "pgdn" => 0xff56,
                "menu" => 0xff67,
                "space" => 0x20,
                "minus" => 0x2d,
                "plus" => 0x2b,
                "comma" => 0x2c,
                "period" => 0x2e,
                "slash" => 0x2f,
                other => {
                    let mut chars = other.chars();
                    match (chars.next(), chars.as_str()) {
                        (Some(c), "") => char_keysym(c),
                        (Some('f'), n) => {
                            let n: i32 = n.parse().ok().filter(|n| (1..=12).contains(n))?;
                            0xffbe + n - 1
                        }
                        _ => return None,
                    }
                }
            })
        })
        .collect()
}

fn token_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("com.adhil.pzync").join("portal_restore_token"))
}

fn load_token() -> Option<String> {
    let token = std::fs::read_to_string(token_path()?).ok()?;
    Some(token.trim().to_string()).filter(|t| !t.is_empty())
}

fn save_token(token: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(path) = token_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path);
    if let Err(e) = file.and_then(|mut f| f.write_all(token.as_bytes())) {
        eprintln!("[wayland] could not save the portal token: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_map_to_keysyms() {
        assert_eq!(parse_chord("Enter"), Some(vec![0xff0d]));
        assert_eq!(parse_chord("ctrl+shift+T"), Some(vec![0xffe3, 0xffe1, 't' as i32]));
        assert_eq!(parse_chord("alt+F4"), Some(vec![0xffe9, 0xffc1]));
        assert_eq!(parse_chord("f"), Some(vec!['f' as i32]));
        assert_eq!(parse_chord("F13"), None);
        assert_eq!(parse_chord("nonsense"), None);
        assert_eq!(parse_chord("ctrl+"), None);
    }

    #[test]
    fn characters_map_to_keysyms() {
        assert_eq!(char_keysym('A'), 0x41);
        assert_eq!(char_keysym('\n'), 0xff0d);
        assert_eq!(char_keysym('€'), 0x0100_20ac);
    }

    #[test]
    fn coordinates_scale_and_clamp() {
        let shot = Some((3840.0, 2160.0));
        let size = Some((1920.0, 1080.0));
        assert_eq!(to_stream((200.0, 100.0), shot, size), (100.0, 50.0));
        assert_eq!(to_stream((9999.0, -5.0), shot, size), (1919.0, 0.0));
        assert_eq!(to_stream((7.0, 8.0), None, size), (7.0, 8.0));
    }

    /// Needs a person to approve the system dialog:
    /// `cargo test --lib portal_round_trip -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn portal_round_trip() {
        let Ok(Reply::Png(png)) = run(Request::Screenshot).map_err(|e| panic!("{e}")) else {
            panic!("expected an image")
        };
        println!("screenshot: {:?}, {} bytes", png_size(&png), png.len());
        if let Some(path) = std::env::var_os("SOCKLINK_TEST_SHOT") {
            std::fs::write(path, &png).unwrap();
        }
    }
}
