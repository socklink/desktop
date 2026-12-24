//! The tools of this computer as functions for the Antigravity CLI, so that it doesn't have to
//! work out a command for every little thing.
//!
//! The CLI starts an MCP server for each conversation. That is this program again, as a small
//! bridge ([`bridge`]): it passes the messages on to [`Server`], inside the running app. There a
//! call goes through the same rules as one from the phone, see `tools::allowed`.

use super::{allowed, Job, Tools};
use crate::agent::policy::Typed;
use crate::agent::protocol::{Call, Outcome};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// What the CLI knows the functions by.
pub const SERVER: &str = "socklink";
/// How this program is started as the bridge.
pub const BRIDGE: &str = "--antigravity-functions";
const PORT: &str = "SOCKLINK_FUNCTIONS_PORT";
const TOKEN: &str = "SOCKLINK_FUNCTIONS_TOKEN";

const MAX_LINE: u64 = 256 * 1024;
const PICTURE_WIDTH: u32 = 1280;
/// Comes before the elements that a step returns with its outcome.
pub const SCREEN: &str = "Now in front:";
/// How long the screen needs after a click or a key.
const SETTLING: Duration = Duration::from_millis(400);
/// The longest wait for a window that opens.
const OPENING: Duration = Duration::from_secs(3);

struct Function {
    name: &'static str,
    about: &'static str,
    /// Name, JSON type, whether it is needed, and what it is.
    arguments: &'static [(&'static str, &'static str, bool, &'static str)],
}

const FUNCTIONS: &[Function] = &[
    Function {
        name: "open_app",
        about: "Open an installed app, or bring it to the front",
        arguments: &[("name", "string", true, "the app's name")],
    },
    Function {
        name: "open",
        about: "Open a file, a folder or a web address with its usual app",
        arguments: &[("target", "string", true, "a path or an https address")],
    },
    Function {
        name: "find_files",
        about: "Find files and folders by words in their names, newest first",
        arguments: &[("name", "string", true, "words"), ("folder", "string", false, "where to look, default is the home folder")],
    },
    Function {
        name: "lookup",
        about: "Read a fact about the computer",
        arguments: &[("topic", "string", true, "disk, memory, battery, date, uptime or network")],
    },
    Function { name: "windows", about: "List the open windows", arguments: &[] },
    Function {
        name: "observe",
        about: "Read the window in front: a snapshot number and its numbered elements",
        arguments: &[("image", "boolean", false, "also take a picture of the screen; only when the elements are not enough")],
    },
    Function {
        name: "click",
        about: "Click an element of the latest snapshot, or a point of the latest picture",
        arguments: &[
            ("snapshot", "integer", false, "with element"),
            ("element", "integer", false, "with snapshot"),
            ("x", "integer", false, "with y"),
            ("y", "integer", false, "with x"),
            ("button", "string", false, "left or right"),
            ("count", "integer", false, "2 for a double click"),
        ],
    },
    Function {
        name: "type_text",
        about: "Type text into an element, or where the cursor is; a line break at the end submits it",
        arguments: &[("text", "string", true, "the text"), ("snapshot", "integer", false, "with element"), ("element", "integer", false, "with snapshot")],
    },
    Function {
        name: "press_key",
        about: "Press a key or a combination",
        arguments: &[("key", "string", true, "such as Escape, Tab or ctrl+t")],
    },
    Function {
        name: "scroll",
        about: "Scroll the window in front",
        arguments: &[("direction", "string", true, "up or down"), ("amount", "integer", false, "steps, default 3")],
    },
    Function {
        name: "drag",
        about: "Drag between two points of the latest picture",
        arguments: &[
            ("from_x", "integer", true, ""),
            ("from_y", "integer", true, ""),
            ("to_x", "integer", true, ""),
            ("to_y", "integer", true, ""),
        ],
    },
    Function {
        name: "volume",
        about: "Read or change the sound volume",
        arguments: &[("level", "integer", false, "0 to 100"), ("change", "string", false, "up or down")],
    },
    Function {
        name: "media",
        about: "Control the music or video that is playing",
        arguments: &[("action", "string", true, "play_pause, next or previous")],
    },
];

fn available(tools: &dyn Tools) -> impl Iterator<Item = &'static Function> {
    let names = tools.names();
    FUNCTIONS.iter().filter(move |f| names.contains(&f.name))
}

impl Function {
    fn to_json(&self) -> Value {
        let kinds: Map<String, Value> =
            self.arguments.iter().map(|(name, kind, _, about)| (name.to_string(), json!({ "type": kind, "description": about }))).collect();
        let needed: Vec<&str> = self.arguments.iter().filter(|a| a.2).map(|a| a.0).collect();
        json!({
            "name": self.name,
            "description": self.about,
            "inputSchema": { "type": "object", "properties": kinds, "required": needed },
        })
    }
}

/// All functions with their arguments, for the system prompt. Without it the CLI spends a turn
/// on looking up each function before its first use.
pub fn overview(tools: &dyn Tools) -> String {
    let line = |f: &Function| {
        let arguments = f.arguments.iter().map(|(name, kind, needed, about)| {
            let optional = if *needed { "" } else { "?" };
            let about = if about.is_empty() { String::new() } else { format!(" ({about})") };
            format!("{name}{optional}: {kind}{about}")
        });
        format!("- {}({}): {}", f.name, arguments.collect::<Vec<_>>().join(", "), f.about)
    };
    available(tools).map(line).collect::<Vec<_>>().join("\n")
}

/// Whether a step of the CLI is a call of one of these functions.
pub fn is_ours(step: &Value) -> bool {
    step["name"] == "call_mcp_tool" && step["rawInput"]["ServerName"] == SERVER
}

/// What a call does, for the phone's list.
pub fn title(step: &Value) -> String {
    let arguments = &step["rawInput"]["Arguments"];
    let text = |name: &str| arguments[name].as_str().unwrap_or_default();
    match step["rawInput"]["ToolName"].as_str().unwrap_or_default() {
        "open_app" => format!("Opening {}", text("name")),
        "open" => format!("Opening {}", text("target")),
        "find_files" => format!("Looking for {}", text("name")),
        "lookup" => format!("Checking the {}", text("topic")),
        "windows" => "Looking at the open windows".to_string(),
        "observe" => "Looking at the screen".to_string(),
        "click" => "Clicking".to_string(),
        "type_text" => format!("Typing “{}”", text("text").trim()),
        "press_key" => format!("Pressing {}", text("key")),
        "scroll" => format!("Scrolling {}", text("direction")),
        "drag" => "Dragging".to_string(),
        "volume" => "Volume".to_string(),
        "media" => "Controlling the player".to_string(),
        _ => "Working".to_string(),
    }
}

/// Carries out a call, after the user agreed where that is needed. What changes the screen also
/// returns the new screen, which saves a turn of looking at it.
pub fn carry_out(name: &str, arguments: &Value, typed: &mut Typed, tools: &dyn Tools, job: &Job) -> Outcome {
    if !available(tools).any(|f| f.name == name) {
        return Outcome::failed(format!("There is no function {name}"));
    }
    let call = match Call::parse(name, arguments) {
        Ok(Call::Observe { image, max_width: None }) => Call::Observe { image, max_width: Some(PICTURE_WIDTH) },
        Ok(call) => call,
        Err(e) => return Outcome::failed(e),
    };
    let before = typed.start(&call);
    let opens = matches!(call, Call::OpenApp { .. } | Call::Open { .. }) && tools.ui_tree();
    let in_front = if opens { look(tools, job) } else { Outcome::ok("") };
    let outcome = match allowed(&call, &before, tools, |title, detail| job.ask(title, detail)) {
        Ok(()) => tools.run(&call, job),
        Err(outcome) => outcome,
    };
    typed.finish(&call, outcome.ok);
    if let Call::Observe { .. } = call {
        return described(outcome);
    }
    if !outcome.ok || !tools.ui_tree() || !(opens || call.uses_screen()) {
        return outcome;
    }
    let until = Instant::now() + OPENING;
    let now = loop {
        std::thread::sleep(SETTLING);
        if job.cancel.is_cancelled() {
            return Outcome::cancelled();
        }
        let now = look(tools, job);
        // A window that opens takes a moment to come to the front and fill up.
        let has_elements = now.data["elements"].as_array().is_some_and(|e| !e.is_empty());
        if !opens || (has_elements && now.data["window"] != in_front.data["window"]) || Instant::now() > until {
            break now;
        }
    };
    Outcome::ok(format!("{}\n\n{SCREEN}\n{}", outcome.text, described(now).text))
}

fn look(tools: &dyn Tools, job: &Job) -> Outcome {
    tools.run(&Call::Observe { image: false, max_width: None }, job)
}

/// An observation as text, a line for each element.
fn described(mut seen: Outcome) -> Outcome {
    if let Some(elements) = seen.data["elements"].as_array() {
        let line = |e: &Value| {
            let text = |name: &str| e[name].as_str().unwrap_or_default();
            let mut line = format!("{} {}", e["id"], text("role"));
            if !text("name").is_empty() {
                line += &format!(" “{}”", text("name"));
            }
            if !text("value").is_empty() {
                line += &format!(" = “{}”", text("value"));
            }
            if e["focused"] == true {
                line += " (focused)";
            }
            if e["enabled"] == false {
                line += " (disabled)";
            }
            line
        };
        let lines: Vec<String> = elements.iter().map(line).collect();
        seen.text = format!("{}\nsnapshot {}\n{}", seen.text, seen.data["snapshot"], lines.join("\n")).trim_end().to_string();
    }
    seen
}

/// The answer to `tools/call`.
fn to_result(outcome: &Outcome) -> Value {
    let mut text = outcome.text.clone();
    if let Some(names) = outcome.data["installed"].as_array() {
        let names: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
        text += &format!(". Installed: {}", names.join(", "));
    }
    let mut content = vec![json!({ "type": "text", "text": text })];
    if let Some(picture) = outcome.data["image"].as_str() {
        content.push(json!({ "type": "image", "data": picture, "mimeType": "image/jpeg" }));
    }
    json!({ "content": content, "isError": !outcome.ok })
}

/// A call that waits for its outcome.
pub struct Request {
    pub name: String,
    pub arguments: Value,
    pub answer: mpsc::Sender<Outcome>,
}

/// Listens for the bridge while the CLI runs. Only programs that know the token are heard.
pub struct Server {
    port: u16,
    token: String,
    closed: Arc<AtomicBool>,
}

impl Server {
    /// `on_call` gets the calls. Whoever has nothing to do with them drops them.
    pub fn start(tools: &dyn Tools, on_call: impl Fn(Request) + Clone + Send + 'static) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let token = uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();
        let closed = Arc::<AtomicBool>::default();
        let list: Arc<Value> = Arc::new(available(tools).map(Function::to_json).collect());
        let (expected, ended) = (token.clone(), closed.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if ended.load(Ordering::SeqCst) {
                    break;
                }
                let (expected, list, on_call) = (expected.clone(), list.clone(), on_call.clone());
                std::thread::spawn(move || serve(stream, &expected, &list, on_call));
            }
        });
        Ok(Self { port, token, closed })
    }

    /// The entry for `mcpServers` of a new conversation.
    pub fn entry(&self, program: &std::path::Path) -> Value {
        json!({
            "name": SERVER,
            "command": program,
            "args": [BRIDGE],
            "env": [{ "name": PORT, "value": self.port.to_string() }, { "name": TOKEN, "value": self.token }],
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        // Wakes the listener.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

fn serve(stream: TcpStream, token: &str, list: &Value, on_call: impl Fn(Request)) {
    let Ok(mut out) = stream.try_clone() else { return };
    let mut lines = BufReader::new(stream);
    let _ = out.set_read_timeout(Some(Duration::from_secs(5)));
    let mut line = Vec::new();
    let mut next = |limit: u64| {
        line.clear();
        match (&mut lines).take(limit).read_until(b'\n', &mut line) {
            Ok(n) if n > 0 && line.ends_with(b"\n") => Some(line.trim_ascii().to_vec()),
            _ => None,
        }
    };
    if next(200).is_some_and(|given| crate::agent::server::same(token.as_bytes(), &given)) {
        let _ = out.set_read_timeout(None);
        while let Some(line) = next(MAX_LINE) {
            let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
            // Without an id it is news that needs no answer.
            if message["id"].is_null() {
                continue;
            }
            let mut reply = json!({ "jsonrpc": "2.0", "id": message["id"] });
            match respond(&message, list, &on_call) {
                Some(result) => reply["result"] = result,
                None => reply["error"] = json!({ "code": -32601, "message": "Not supported" }),
            }
            if writeln!(out, "{reply}").is_err() {
                break;
            }
        }
    }
    let _ = out.shutdown(Shutdown::Both);
}

fn respond(message: &Value, list: &Value, on_call: &impl Fn(Request)) -> Option<Value> {
    let params = &message["params"];
    Some(match message["method"].as_str()? {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER, "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": list }),
        "tools/call" => {
            let (answer, outcome) = mpsc::channel();
            on_call(Request { name: params["name"].as_str()?.to_string(), arguments: params["arguments"].clone(), answer });
            to_result(&outcome.recv().unwrap_or_else(|_| Outcome::failed("Nobody is waiting for this any more")))
        }
        _ => return None,
    })
}

/// Runs as the bridge if this program was started as one: standard input and output on one side,
/// the running app on the other. False when it should start normally.
pub fn bridge() -> bool {
    if std::env::args().nth(1).as_deref() != Some(BRIDGE) {
        return false;
    }
    let variable = |name| std::env::var(name).ok();
    let app = variable(PORT).and_then(|p| p.parse::<u16>().ok()).and_then(|p| TcpStream::connect((Ipv4Addr::LOCALHOST, p)).ok());
    let (Some(mut app), Some(token)) = (app, variable(TOKEN)) else { return true };
    let Ok(mut from_app) = app.try_clone() else { return true };
    if writeln!(app, "{token}").is_err() {
        return true;
    }
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut app);
        let _ = app.shutdown(Shutdown::Write);
    });
    let mut out = std::io::stdout().lock();
    let mut part = [0; 16 * 1024];
    while let Ok(n @ 1..) = from_app.read(&mut part) {
        if out.write_all(&part[..n]).and_then(|_| out.flush()).is_err() {
            break;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::super::testing::{fake_desktop, was_done};
    use super::*;
    use std::sync::Mutex;

    /// Says hello with `token` and returns what comes back for each message.
    fn talk(server: &Server, token: &str, messages: &[Value]) -> Vec<Value> {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
        writeln!(stream, "{token}").unwrap();
        for m in messages {
            let _ = writeln!(stream, "{m}");
        }
        let _ = stream.shutdown(Shutdown::Write);
        BufReader::new(stream).lines().map_while(Result::ok).map(|l| serde_json::from_str(&l).unwrap()).collect()
    }

    fn message(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    #[test]
    fn speaks_mcp_with_whoever_knows_the_token() {
        let desktop = fake_desktop();
        let server = Server::start(desktop.as_ref(), |r| {
            let _ = r.answer.send(Outcome::ok(format!("{} {}", r.name, r.arguments)).with(json!({ "image": "abc" })));
        })
        .unwrap();
        let messages = [
            message(1, "server/discover", json!({})),
            message(2, "initialize", json!({ "protocolVersion": "2025-11-25" })),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            message(3, "tools/list", json!({})),
            message(4, "tools/call", json!({ "name": "click", "arguments": { "x": 1 } })),
        ];
        let r = talk(&server, &server.token, &messages);
        assert_eq!(r.len(), 4);
        assert_eq!(r[0]["error"]["code"], -32601);
        assert_eq!(r[1]["result"]["protocolVersion"], "2025-11-25");
        let tools = r[2]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.iter().map(|t| &t["name"]).collect::<Vec<_>>(), ["click"], "only what this computer has");
        assert_eq!(r[3]["result"]["content"][0]["text"], "click {\"x\":1}");
        assert_eq!(r[3]["result"]["content"][1], json!({ "type": "image", "data": "abc", "mimeType": "image/jpeg" }));
        assert!(talk(&server, "wrong", &messages).is_empty());
        assert!(talk(&server, "", &messages).is_empty());
    }

    fn run(name: &str, arguments: Value, answer: Option<bool>) -> (Outcome, Vec<String>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        let job = Job::new(Arc::default(), |_, _| {}, move |title, detail| {
            a.lock().unwrap().push(format!("{title}: {detail}"));
            answer
        });
        let outcome = carry_out(name, &arguments, &mut Typed::default(), fake_desktop().as_ref(), &job);
        let asked = asked.lock().unwrap().clone();
        (outcome, asked)
    }

    #[test]
    fn a_risky_click_needs_the_user_here_too() {
        let delete = json!({ "snapshot": 1, "element": 2, "count": 2 });
        let call = Call::parse("click", &delete).unwrap();
        let (r, asked) = run("click", delete.clone(), Some(false));
        assert_eq!((r.ok, asked), (false, vec!["Press a button: Delete file".to_string()]));
        assert_eq!(was_done(&call), 0);
        assert!(run("click", delete, Some(true)).0.ok);
        assert_eq!(was_done(&call), 1);
        let (r, asked) = run("click", json!({ "snapshot": 1, "element": 1 }), None);
        assert_eq!((r.ok, asked.len()), (true, 0));
    }

    #[test]
    fn other_tools_are_out_of_reach() {
        for name in ["run_command", "antigravity", "antigravity_sign_in", "open_app", ""] {
            assert!(!run(name, json!({ "command": "echo x", "prompt": "x", "name": "x" }), Some(true)).0.ok, "{name}");
        }
    }

    #[test]
    fn every_function_can_be_read_and_none_is_unknown() {
        for f in FUNCTIONS {
            let e = Call::parse(f.name, &json!({})).err().unwrap_or_default();
            assert!(!e.contains("unknown tool"), "{}", f.name);
        }
    }

    #[test]
    fn a_screen_is_described_in_lines() {
        let seen = Outcome::ok("Editor – 2 elements").with(json!({ "snapshot": 7, "elements": [
            { "id": 1, "role": "button", "name": "Save", "value": "", "focused": false, "enabled": false },
            { "id": 2, "role": "text", "name": "", "value": "hi", "focused": true, "enabled": true },
        ] }));
        assert_eq!(described(seen).text, "Editor – 2 elements\nsnapshot 7\n1 button “Save” (disabled)\n2 text = “hi” (focused)");
    }
}
