//! A phone and a desktop for tests. The desktop runs commands and lookups for real, but only
//! notes what would have happened on the screen.

use super::protocol::{Call, ElementRef, Outcome};
use super::tools::{command, lookup, Job, Tools};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the fake desktop did. One list for the process, so tests use texts of their own.
static DONE: Mutex<Vec<Call>> = Mutex::new(Vec::new());

pub fn was_done(wanted: &Call) -> usize {
    DONE.lock().unwrap().iter().filter(|c| *c == wanted).count()
}

struct FakeDesktop;

pub fn fake_desktop() -> Arc<dyn Tools> {
    Arc::new(FakeDesktop)
}

impl Tools for FakeDesktop {
    fn names(&self) -> Vec<&'static str> {
        vec!["run_command", "click"]
    }
    fn ui_tree(&self) -> bool {
        true
    }
    fn element_name(&self, element: ElementRef) -> Option<String> {
        match (element.snapshot, element.element) {
            (1, 1) => Some("Save".to_string()),
            (1, 2) => Some("Delete file".to_string()),
            _ => None,
        }
    }
    fn run(&self, call: &Call, job: &Job) -> Outcome {
        DONE.lock().unwrap().push(call.clone());
        match call {
            Call::RunCommand { command } => command::run(command, job),
            Call::Lookup(topic) => lookup::look_up(*topic, &job.cancel),
            Call::OpenApp { .. } => panic!("a bug in a tool"),
            Call::Scroll { .. } => {
                std::thread::sleep(Duration::from_millis(400));
                Outcome::ok("Scrolled")
            }
            _ => Outcome::ok("Done"),
        }
    }
}

/// Both ends of a connection on this computer.
pub fn connect() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let phone = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (phone, listener.accept().unwrap().0)
}

pub struct Phone {
    pub stream: TcpStream,
    lines: BufReader<TcpStream>,
}

impl Phone {
    pub fn new(stream: TcpStream) -> Self {
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Self { lines: BufReader::new(stream.try_clone().unwrap()), stream }
    }

    pub fn send(&mut self, message: Value) {
        writeln!(self.stream, "{message}").unwrap();
    }

    pub fn call(&mut self, id: u64, tool: &str, args: Value) {
        self.send(json!({ "type": "call", "id": id, "tool": tool, "args": args }));
    }

    pub fn approve(&mut self, id: u64, nonce: &str, allow: bool) {
        self.send(json!({ "type": "approve", "id": id, "approval": nonce, "allow": allow }));
    }

    /// None when the computer closed the connection.
    pub fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.lines.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).expect("one JSON object per line")),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => None,
            Err(e) => panic!("nothing came: {e}"),
        }
    }

    /// The next message that isn't progress.
    pub fn answer(&mut self) -> Value {
        loop {
            let m = self.next().expect("the connection closed");
            if m["type"] != "progress" {
                return m;
            }
        }
    }

    pub fn is_silent(&mut self) -> bool {
        self.stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut line = String::new();
        let silent = self.lines.read_line(&mut line).is_err();
        self.stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        silent
    }
}

/// Whether a process with this exact argument runs. Tests give each sleep its own length.
#[cfg(target_os = "linux")]
pub fn is_running(argument: &str) -> bool {
    std::fs::read_dir("/proc").unwrap().flatten().any(|p| {
        let line = std::fs::read(p.path().join("cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = line.split(|b| *b == 0).collect();
        args.first() == Some(&&b"sleep"[..]) && args.contains(&argument.as_bytes())
    })
}

pub fn eventually(mut check: impl FnMut() -> bool) -> bool {
    for _ in 0..150 {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}
