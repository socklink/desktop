//! What the agent can do on this computer.

pub mod antigravity;
pub mod apps;
pub mod command;
pub mod files;
pub mod functions;
pub mod input;
pub mod lookup;
pub mod screen;
pub mod sound;
pub mod windows;

use self::antigravity::Antigravity;
use super::policy::{self, Decision};
use super::protocol::{Button, Call, ElementRef, Outcome, Target};
use super::ui_tree::{self, Element, Failure, UiTree, Window};
use serde_json::{json, Value};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The tools of one connection. A trait so that tests never touch the real desktop.
pub trait Tools: Send + Sync {
    fn names(&self) -> Vec<&'static str>;
    fn ui_tree(&self) -> bool;
    /// Full name of an element from the latest `observe`; None when it is from an older one.
    fn element_name(&self, element: ElementRef) -> Option<String>;
    fn run(&self, call: &Call, job: &Job) -> Outcome;
}

/// Applies the rules to a call, and asks the user where they say so. Err is why it must not run.
pub fn allowed(call: &Call, typed: &str, tools: &dyn Tools, ask: impl FnOnce(&str, &str) -> Option<bool>) -> Result<(), Outcome> {
    let element = match call.element() {
        Some(element) => Some(tools.element_name(element).ok_or_else(Outcome::stale)?),
        None => None,
    };
    match policy::decide(call, &policy::Context { typed, element: element.as_deref() }) {
        Decision::Allow => Ok(()),
        Decision::Refuse(why) => Err(Outcome::refused(why)),
        Decision::Ask { title, detail } => match ask(&title, &detail) {
            Some(true) => Ok(()),
            Some(false) => Err(Outcome::refused("You didn't allow it")),
            None => Err(Outcome::cancelled()),
        },
    }
}

/// Makes the tools for a new connection.
pub type ToolBox = fn() -> Arc<dyn Tools>;

/// Stops a call, and the process it started, from another thread.
#[derive(Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    /// Held while a child is started or reaped, so its id can't belong to anything else.
    child: Mutex<Option<u32>>,
}

impl Cancel {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.kill_child();
    }

    fn start(&self, program: &mut Command) -> Result<Child, String> {
        let mut running = self.child.lock().unwrap();
        if self.is_cancelled() {
            return Err("Cancelled".to_string());
        }
        let child = program.spawn().map_err(|e| {
            let name = program.get_program().to_string_lossy();
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("'{name}' is not installed on the computer")
            } else {
                format!("{name} could not start: {e}")
            }
        })?;
        *running = Some(child.id());
        Ok(child)
    }

    fn try_wait(&self, child: &mut Child) -> Result<Option<ExitStatus>, String> {
        let mut running = self.child.lock().unwrap();
        let status = child.try_wait().map_err(|e| e.to_string())?;
        if status.is_some() {
            *running = None;
        }
        Ok(status)
    }

    /// Ends the child and everything it started in its process group.
    fn kill_child(&self) {
        let running = self.child.lock().unwrap();
        let Some(pid) = *running else { return };
        #[cfg(unix)]
        {
            use nix::sys::signal::{killpg, Signal};
            let _ = killpg(nix::unistd::Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).output();
        }
    }
}

/// What a running call needs from the connection.
pub struct Job {
    pub cancel: Arc<Cancel>,
    report: Box<Report>,
    ask: Box<Ask>,
}

type Report = dyn Fn(&str, Option<&Value>) + Send;
type Ask = dyn Fn(&str, &str) -> Option<bool> + Send;

impl Job {
    pub fn new(
        cancel: Arc<Cancel>,
        report: impl Fn(&str, Option<&Value>) + Send + 'static,
        ask: impl Fn(&str, &str) -> Option<bool> + Send + 'static,
    ) -> Self {
        Self { cancel, report: Box::new(report), ask: Box::new(ask) }
    }

    pub fn progress(&self, text: &str) {
        (self.report)(text, None);
    }

    /// A step for the phone's list, see `ToPhone::Progress`.
    pub fn step(&self, step: &Value) {
        (self.report)(step["title"].as_str().unwrap_or_default(), Some(step));
    }

    /// Asks the user in the middle of a call. None when the call was cancelled meanwhile.
    pub fn ask(&self, title: &str, detail: &str) -> Option<bool> {
        (self.ask)(title, detail)
    }

    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self::new(Arc::default(), |_, _| {}, |_, _| None)
    }
}

/// The real desktop.
pub struct Desktop {
    ui: Box<dyn UiTree>,
    seen: Mutex<Seen>,
    antigravity: Antigravity,
}

/// The latest `observe`.
#[derive(Default)]
struct Seen {
    snapshot: u64,
    window: Window,
}

impl Desktop {
    pub fn open() -> Arc<dyn Tools> {
        Arc::new(Self { ui: ui_tree::open(), seen: Mutex::default(), antigravity: Antigravity::new() })
    }

    fn find(&self, wanted: ElementRef) -> Option<Element> {
        let seen = self.seen.lock().unwrap();
        if wanted.snapshot != seen.snapshot {
            return None;
        }
        seen.window.elements.iter().find(|e| e.id == wanted.element).cloned()
    }

    fn observe(&self, image: bool, max_width: Option<u32>, job: &Job) -> Outcome {
        let window = self.ui.read();
        let picture = if image && !job.cancel.is_cancelled() {
            job.progress("Taking a picture of the screen");
            Some(screen::picture(max_width))
        } else {
            None
        };
        let (width, height) = screen::last_size();

        let mut text = match (window.title.is_empty(), window.elements.len()) {
            (true, 0) => "The window in front doesn't describe itself".to_string(),
            (_, n) => format!("{} – {} elements", window.title, n),
        };
        let mut data = json!({
            "window": { "app": window.app, "title": window.title },
            "elements": window.elements.iter().map(Element::to_json).collect::<Vec<_>>(),
            "width": width,
            "height": height,
        });
        let mut ok = true;
        match picture {
            Some(Ok(jpeg)) => data["image"] = Value::String(jpeg),
            Some(Err(e)) => {
                // The elements alone are still worth having.
                ok = !window.elements.is_empty();
                text = if ok { format!("{text}. No picture: {e}") } else { format!("The screen can't be seen: {e}") };
            }
            None => {}
        }

        let mut seen = self.seen.lock().unwrap();
        seen.snapshot += 1;
        seen.window = window;
        data["snapshot"] = json!(seen.snapshot);
        Outcome { ok, text, data }
    }

    fn click(&self, target: Target, button: Button, count: u32) -> Outcome {
        match target {
            Target::Point(x, y) => input::click(x, y, button, count).map(|_| format!("Clicked at {x}, {y}")).into(),
            Target::Element(wanted) => {
                let Some(element) = self.find(wanted) else { return Outcome::stale() };
                match self.ui.press(&element, button, count) {
                    Ok(()) => Outcome::ok(format!("Clicked {}", element.label())),
                    Err(e) => e.into(),
                }
            }
        }
    }

    fn type_text(&self, text: &str, into: Option<ElementRef>, job: &Job) -> Outcome {
        if let Some(wanted) = into {
            let Some(element) = self.find(wanted) else { return Outcome::stale() };
            match self.ui.enter_text(&element, text) {
                Ok(true) => return Outcome::ok(format!("Typed into {}", element.label())),
                // It has the focus now, so the keyboard can do the rest.
                Ok(false) => {}
                Err(e) => return e.into(),
            }
        }
        input::type_text(text, &|| job.cancel.is_cancelled()).map(|_| "Typed the text".to_string()).into()
    }
}

impl Tools for Desktop {
    fn names(&self) -> Vec<&'static str> {
        let mut names = vec![
            "open_app", "open", "find_files", "lookup", "volume", "media", "run_command", "windows", "observe",
            "antigravity", "antigravity_prepare", "antigravity_status", "antigravity_sign_in",
        ];
        // Elsewhere there are only screenshots so far.
        if cfg!(target_os = "linux") {
            names.extend(["click", "type_text", "press_key", "scroll", "drag"]);
        }
        names
    }

    fn ui_tree(&self) -> bool {
        self.ui.available()
    }

    fn element_name(&self, element: ElementRef) -> Option<String> {
        self.find(element).map(|e| e.full_name)
    }

    fn run(&self, call: &Call, job: &Job) -> Outcome {
        if !self.names().contains(&call.tool()) {
            return Outcome::failed(format!("{} is not available on this computer yet", call.tool()));
        }
        match call {
            Call::OpenApp { name } => apps::open(name, job),
            Call::Open { target } => files::open(target, job),
            Call::FindFiles { name, folder } => files::find(name, folder.as_deref(), job),
            Call::Volume(change) => sound::volume(*change),
            Call::Media(action) => sound::media(*action),
            Call::Lookup(topic) => lookup::look_up(*topic, &job.cancel),
            Call::RunCommand { command } => command::run(command, job),
            Call::Windows => windows::list(self.ui.as_ref()),
            Call::Observe { image, max_width } => self.observe(*image, *max_width, job),
            Call::Click { target, button, count } => self.click(*target, *button, *count),
            Call::TypeText { text, element } => self.type_text(text, *element, job),
            Call::PressKey { key } => input::press_key(key).map(|_| format!("Pressed {key}")).into(),
            Call::Scroll { up, amount } => {
                let direction = if *up { "up" } else { "down" };
                input::scroll(*up, *amount).map(|_| format!("Scrolled {direction}")).into()
            }
            Call::Drag { from, to } => input::drag(*from, *to).map(|_| "Dragged".to_string()).into(),
            Call::Antigravity { prompt } => self.antigravity.ask(prompt, self, job),
            Call::AntigravityPrepare => self.antigravity.prepare(self, job),
            Call::AntigravityStatus => self.antigravity.status(job),
            Call::AntigravitySignIn => self.antigravity.sign_in(self, job),
        }
    }
}

impl From<Failure> for Outcome {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Stale => Outcome::stale(),
            Failure::Other(text) => Outcome::failed(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Looks at the real screen, and only looks. The desktop may ask for permission first:
    /// `cargo test --lib observes_the_real_screen -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn observes_the_real_screen() {
        let desktop = Desktop::open();
        let look = |image, max_width| {
            let started = std::time::Instant::now();
            let mut r = desktop.run(&Call::Observe { image, max_width }, &Job::for_tests());
            let jpeg = r.data.as_object_mut().unwrap().remove("image").map(|i| i.as_str().unwrap().to_string());
            println!("{} ok={} in {:?}: {} elements, image {:?} KB, {}x{}, snapshot {}", r.text, r.ok, started.elapsed(),
                r.data["elements"].as_array().unwrap().len(), jpeg.as_ref().map(|j| j.len() / 1024),
                r.data["width"], r.data["height"], r.data["snapshot"]);
            jpeg
        };
        look(false, None);
        let jpeg = look(true, Some(1280));
        look(false, None);
        if let (Some(path), Some(jpeg)) = (std::env::var_os("SOCKLINK_TEST_SHOT"), jpeg) {
            use base64::Engine;
            std::fs::write(path, base64::engine::general_purpose::STANDARD.decode(jpeg).unwrap()).unwrap();
        }
        println!("{}", desktop.run(&Call::Windows, &Job::for_tests()).text);
    }

    #[test]
    fn a_cancelled_child_is_killed_and_forgotten() {
        let cancel = Cancel::default();
        let mut child = cancel.start(&mut Command::new(if cfg!(windows) { "hostname" } else { "true" })).unwrap();
        while cancel.try_wait(&mut child).unwrap().is_none() {}
        assert!(cancel.child.lock().unwrap().is_none(), "its id may belong to someone else now");
        cancel.cancel();
        assert!(cancel.is_cancelled());
    }
}
