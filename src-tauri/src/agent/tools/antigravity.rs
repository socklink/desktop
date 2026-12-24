//! Hands a request to the Antigravity CLI (`agy`) on this computer and reports what it does.
//!
//! It is spoken to over the Agent Client Protocol: JSON-RPC, one message per line. The CLI asks
//! before it runs a command or changes a file, as its own settings say, and every such question
//! goes to the phone. Nothing here ever answers one by itself, except with no. The one exception
//! are this computer's own `functions`: they follow the rules in `policy`, which ask as well.
//!
//! What makes it quick: the functions, their overview in the system prompt, a skill for longer
//! work in windows, and `prepare`, which starts the conversation before the first request.

use super::command::{execute, home};
use super::functions::{self, Request, Server};
use super::{Job, Tools};
use crate::agent::policy::Typed;
use crate::agent::protocol::Outcome;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

const START_LIMIT: Duration = Duration::from_secs(60);
/// Signing in happens in a browser, at the user's pace.
const SIGN_IN_LIMIT: Duration = Duration::from_secs(10 * 60);
const CHECK_LIMIT: Duration = Duration::from_secs(30);
/// How long a cancelled request may take to wind down before the CLI is ended.
const WIND_DOWN: Duration = Duration::from_secs(3);
/// The phone gives up after 45 seconds without a message.
const SIGN_OF_LIFE: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(100);
const MAX_DETAIL: usize = 1500;

const SIGN_IN_METHOD: &str = "oauth-personal";
/// JSON-RPC error of the protocol for "sign in first".
const AUTH_REQUIRED: i64 = -32000;

/// Part of the system prompt, or in front of the first request where a CLI can't add to it.
const PREFACE: &str = "You are reached through SockLink: the user speaks to you from their phone and wants things done on \
this computer, starting in their home folder. Your last message is read aloud, so make it one or two short plain sentences \
without Markdown. If something important is unclear, ask one short question instead of guessing.";

/// Goes before the list of functions.
const FUNCTIONS: &str = "The MCP server `socklink` gives you functions for this computer. Prefer them over commands and scripts: they \
are faster and mostly need no approval. This is the complete list with all arguments, so call them right away, without \
reading their schema or instructions first:";

const SKILL: &str = include_str!("antigravity_skill.md");

/// The CLI as one connection uses it. It keeps running between requests, so it remembers them.
pub struct Antigravity {
    program: Option<PathBuf>,
    /// What the CLI starts to reach the functions, see `functions::bridge`. None offers none.
    bridge: Option<PathBuf>,
    client: Mutex<Option<Client>>,
}

impl Antigravity {
    pub fn new() -> Self {
        Self::with(find(), this_program())
    }

    fn with(program: Option<PathBuf>, bridge: Option<PathBuf>) -> Self {
        Self { program, bridge, client: Mutex::default() }
    }

    /// Whether it is installed and signed in. Starts no conversation.
    pub fn status(&self, job: &Job) -> Outcome {
        let Some(program) = &self.program else {
            return Outcome::ok(NOT_INSTALLED).with(json!({ "installed": false, "signed_in": false }));
        };
        let ask = |argument: &str| {
            let mut c = Command::new(program);
            c.arg(argument);
            execute(c, &job.cancel, CHECK_LIMIT)
        };
        let version = ask("--version").map(|v| v.output.trim().to_string()).unwrap_or_default();
        // Listing the models is the cheapest thing that needs an account.
        let models = match ask("models") {
            Ok(done) => done,
            Err(e) => return Outcome::failed(e),
        };
        let signed_in = models.exit_code == Some(0);
        if !signed_in && !models.output.to_lowercase().contains("sign in") {
            let why = models.output.trim().lines().last().unwrap_or("it didn't answer").to_string();
            return Outcome::failed(format!("Antigravity couldn't be checked: {why}"));
        }
        let text = if signed_in { "Antigravity is ready" } else { SIGNED_OUT };
        Outcome::ok(text).with(json!({ "installed": true, "signed_in": signed_in, "version": version }))
    }

    /// Opens Google's sign-in page in this computer's browser and waits until the user is done.
    pub fn sign_in(&self, tools: &dyn Tools, job: &Job) -> Outcome {
        self.with_client(tools, job, |client| {
            job.progress("Finish signing in in the browser on your computer");
            let params = json!({ "methodId": SIGN_IN_METHOD });
            client.request("authenticate", params, job, Some(SIGN_IN_LIMIT), &mut ignore)?;
            Ok(Outcome::ok("Signed in to Antigravity"))
        })
    }

    /// Carries out a request. The text of the outcome is the answer.
    pub fn ask(&self, prompt: &str, tools: &dyn Tools, job: &Job) -> Outcome {
        self.with_client(tools, job, |client| client.prompt(prompt, tools, job))
    }

    /// Starts the conversation, which takes some seconds, before there is a request.
    pub fn prepare(&self, tools: &dyn Tools, job: &Job) -> Outcome {
        self.with_client(tools, job, |client| client.conversation(tools, job).map(|_| Outcome::ok("Antigravity is ready")))
    }

    fn with_client(&self, tools: &dyn Tools, job: &Job, work: impl FnOnce(&mut Client) -> Result<Outcome, Problem>) -> Outcome {
        let Some(program) = &self.program else {
            return Outcome::failed(NOT_INSTALLED).with(json!({ "reason": "not_installed" }));
        };
        let Some(mut slot) = self.wait_for_turn(job) else {
            return Outcome::failed("Antigravity is still busy with something else");
        };
        if !slot.as_mut().is_some_and(Client::is_alive) {
            *slot = None;
        }
        let result = match slot.take() {
            Some(client) => Ok(client),
            None => Client::start(program, self.bridge.clone(), tools, job),
        }
        .and_then(|client| work(slot.insert(client)));
        match result {
            Ok(outcome) => outcome,
            Err(problem) => {
                // Whatever state it is in now, the next request gets a fresh one.
                *slot = None;
                match problem {
                    Problem::Cancelled => Outcome::cancelled(),
                    Problem::SignedOut => Outcome::failed(SIGNED_OUT).with(json!({ "reason": "signed_out" })),
                    Problem::Other(text) => Outcome::failed(text),
                }
            }
        }
    }

    /// It may still be starting, or a request that was just cancelled winding down.
    fn wait_for_turn(&self, job: &Job) -> Option<MutexGuard<'_, Option<Client>>> {
        let deadline = Instant::now() + START_LIMIT;
        loop {
            match self.client.try_lock() {
                Ok(slot) => return Some(slot),
                Err(TryLockError::Poisoned(slot)) => return Some(slot.into_inner()),
                Err(TryLockError::WouldBlock) => {}
            }
            if job.cancel.is_cancelled() || Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(TICK);
        }
    }
}

const NOT_INSTALLED: &str = "The Antigravity CLI is not installed on this computer";
const SIGNED_OUT: &str = "Antigravity is signed out on this computer";

/// A desktop app often starts without `~/.local/bin`, where the CLI installs itself.
fn find() -> Option<PathBuf> {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(home().map(|h| h.join(".local").join("bin")))
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}

/// The path of this program, also after an update has replaced the file.
fn this_program() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    let name = path.to_string_lossy();
    Some(name.strip_suffix(" (deleted)").map_or(path.clone(), PathBuf::from))
}

/// Puts the skill where the CLI finds it for these conversations only. Returns the folder to
/// name when one starts.
fn install_skill(data: &Path) -> std::io::Result<PathBuf> {
    let folder = data.join("antigravity");
    let file = folder.join(".agents").join("skills").join(functions::SERVER).join("SKILL.md");
    if std::fs::read_to_string(&file).ok().as_deref() != Some(SKILL) {
        std::fs::create_dir_all(file.parent().expect("has folders"))?;
        std::fs::write(&file, SKILL)?;
    }
    Ok(folder)
}

/// Where this app keeps its files.
fn data_folder() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = if cfg!(windows) {
        set("APPDATA")
    } else if cfg!(target_os = "macos") {
        home().map(|h| h.join("Library/Application Support"))
    } else {
        set("XDG_DATA_HOME").or_else(|| home().map(|h| h.join(".local/share")))
    };
    Some(base?.join("com.adhil.pzync"))
}

enum Problem {
    Cancelled,
    SignedOut,
    Other(String),
}

impl Problem {
    fn ended() -> Self {
        Problem::Other("Antigravity ended unexpectedly".to_string())
    }
}

/// A running `agy acp`.
struct Client {
    child: Child,
    input: ChildStdin,
    messages: mpsc::Receiver<Message>,
    last_id: u64,
    session: Option<String>,
    /// The functions, for as long as the CLI runs, and the program that leads to them.
    functions: Option<(Server, PathBuf)>,
    /// Whether the CLI lets a client add to its system prompt.
    takes_system_prompt: bool,
    /// What the first request has to say instead.
    preface: Option<String>,
    typed: Typed,
}

/// What is known of a request while it runs.
#[derive(Default)]
struct Turn {
    /// Since the last step.
    said: String,
    /// Whether the last step was refused or didn't work.
    failed: bool,
}

enum Message {
    FromCli(Value),
    /// The CLI calls one of this computer's functions.
    Function(Request),
    Ended,
}

/// Called for whatever arrives before the answer to a request.
type Handler<'a> = &'a mut dyn FnMut(&mut Client, Message);

/// Dropping a function call answers it: nobody is waiting for it.
fn ignore(_: &mut Client, _: Message) {}

impl Client {
    fn start(program: &Path, bridge: Option<PathBuf>, tools: &dyn Tools, job: &Job) -> Result<Self, Problem> {
        job.progress("Starting Antigravity");
        let mut command = Command::new(program);
        command.arg("acp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        if let Some(home) = home() {
            command.current_dir(home);
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|e| Problem::Other(format!("Antigravity could not start: {e}")))?;
        let input = child.stdin.take().expect("piped");
        let output = child.stdout.take().expect("piped");
        let (sender, messages) = mpsc::channel();
        let calls = sender.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if let Ok(message) = serde_json::from_str::<Value>(&line) {
                    if sender.send(Message::FromCli(message)).is_err() {
                        return;
                    }
                }
            }
            let _ = sender.send(Message::Ended);
        });
        // Without the functions it still works, only slower.
        let functions = bridge.and_then(|bridge| {
            let server = Server::start(tools, move |request| drop(calls.send(Message::Function(request))));
            Some((server.ok()?, bridge))
        });
        let mut client = Self {
            child, input, messages, functions,
            last_id: 0, session: None, takes_system_prompt: false, preface: None, typed: Typed::default(),
        };
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
            "clientInfo": { "name": "SockLink", "version": env!("CARGO_PKG_VERSION") },
        });
        let able = client.request("initialize", params, job, Some(START_LIMIT), &mut ignore)?;
        client.takes_system_prompt = able["agentCapabilities"]["_meta"]["antigravity"]["systemPrompt"]["append"] == true;
        Ok(client)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn send(&mut self, message: Value) -> Result<(), Problem> {
        writeln!(self.input, "{message}").and_then(|_| self.input.flush()).map_err(|_| Problem::ended())
    }

    /// Sends a request and waits for its answer. When the call is cancelled, a running prompt
    /// is told to stop first, so that it can end the commands it started.
    fn request(&mut self, method: &str, params: Value, job: &Job, limit: Option<Duration>, on_message: Handler) -> Result<Value, Problem> {
        self.last_id += 1;
        let id = self.last_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let started = Instant::now();
        let mut alive = Instant::now();
        let mut stopping: Option<Instant> = None;
        loop {
            if job.cancel.is_cancelled() {
                let since = match stopping {
                    Some(since) => since,
                    None => {
                        let session = self.session.clone().filter(|_| method == "session/prompt").ok_or(Problem::Cancelled)?;
                        self.send(json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } }))?;
                        *stopping.insert(Instant::now())
                    }
                };
                if since.elapsed() > WIND_DOWN {
                    return Err(Problem::Cancelled);
                }
            }
            if limit.is_some_and(|limit| started.elapsed() > limit) {
                return Err(Problem::Other("Antigravity took too long to answer".to_string()));
            }
            if alive.elapsed() > SIGN_OF_LIFE {
                alive = Instant::now();
                job.progress("Still working");
            }
            let message = match self.messages.recv_timeout(TICK) {
                Ok(Message::FromCli(message)) => message,
                Ok(call @ Message::Function(_)) => {
                    on_message(self, call);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Ok(Message::Ended) | Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Problem::ended()),
            };
            if message.get("method").is_some() {
                on_message(self, Message::FromCli(message));
            } else if message["id"] == json!(id) {
                let error = &message["error"];
                if error.is_null() {
                    return Ok(message["result"].clone());
                }
                if error["code"] == json!(AUTH_REQUIRED) {
                    return Err(Problem::SignedOut);
                }
                let why = error["message"].as_str().unwrap_or("something went wrong");
                return Err(Problem::Other(format!("Antigravity: {why}")));
            }
        }
    }

    /// The conversation, started if there is none yet.
    fn conversation(&mut self, tools: &dyn Tools, job: &Job) -> Result<String, Problem> {
        if let Some(session) = &self.session {
            return Ok(session.clone());
        }
        let folder = home().ok_or_else(|| Problem::Other("There is no home folder to work in".to_string()))?;
        let mut params = json!({ "cwd": folder, "mcpServers": [] });
        let mut guide = PREFACE.to_string();
        if let Some((server, bridge)) = &self.functions {
            params["mcpServers"] = json!([server.entry(bridge)]);
            guide = format!("{guide}\n\n{FUNCTIONS}\n{}", functions::overview(tools));
            if let Some(Ok(skill)) = data_folder().map(|d| install_skill(&d)) {
                params["additionalDirectories"] = json!([skill]);
            }
        }
        if self.takes_system_prompt {
            params["_meta"] = json!({ "antigravity": { "systemPrompt": { "append": guide } } });
        } else {
            self.preface = Some(guide);
        }
        let made = self.request("session/new", params, job, Some(START_LIMIT), &mut ignore)?;
        let session = made["sessionId"].as_str().ok_or_else(Problem::ended)?.to_string();
        self.session = Some(session.clone());
        Ok(session)
    }

    fn prompt(&mut self, prompt: &str, tools: &dyn Tools, job: &Job) -> Result<Outcome, Problem> {
        let session = self.conversation(tools, job)?;
        let text = match self.preface.take() {
            Some(guide) => format!("{guide}\n\nThe request: {prompt}"),
            None => prompt.to_string(),
        };
        // What came after the last request ended. Function calls from then belong to nobody.
        let mut turn = Turn::default();
        while let Ok(message) = self.messages.try_recv() {
            match message {
                Message::FromCli(message) => self.react(&message, &mut turn, job),
                Message::Function(_) => {}
                Message::Ended => return Err(Problem::ended()),
            }
        }
        turn = Turn::default();
        let params = json!({ "sessionId": session, "prompt": [{ "type": "text", "text": text }] });
        let result = self.request("session/prompt", params, job, None, &mut |client, message| match message {
            Message::FromCli(message) => client.react(&message, &mut turn, job),
            Message::Function(call) if !job.cancel.is_cancelled() => {
                let outcome = functions::carry_out(&call.name, &call.arguments, &mut client.typed, tools, job);
                turn.failed = !outcome.ok;
                let _ = call.answer.send(outcome);
            }
            Message::Function(_) | Message::Ended => {}
        })?;
        if job.cancel.is_cancelled() {
            return Ok(Outcome::cancelled());
        }
        let answer = plain(&turn.said);
        Ok(match result["stopReason"].as_str() {
            // It may say nothing more after a no, which must not sound like success.
            Some("end_turn") if answer.is_empty() && turn.failed => Outcome::failed("The last step wasn't carried out, so this isn't done"),
            Some("end_turn") if answer.is_empty() => Outcome::ok("Done."),
            Some("end_turn") => Outcome::ok(answer),
            Some("refusal") => Outcome::failed(if answer.is_empty() { "Antigravity declined to do that".to_string() } else { answer }),
            Some("cancelled") => Outcome::failed("Antigravity stopped before it was done"),
            _ => Outcome::failed("Antigravity ran out of room before it was done"),
        })
    }

    /// Something that happens while a prompt runs.
    fn react(&mut self, message: &Value, turn: &mut Turn, job: &Job) {
        let params = &message["params"];
        match message["method"].as_str() {
            Some("session/update") => {
                let update = &params["update"];
                match update["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") => turn.said.push_str(update["content"]["text"].as_str().unwrap_or_default()),
                    Some("tool_call") => {
                        // What was said before a step only announces it.
                        turn.said.clear();
                        if !is_preparation(update) {
                            job.step(&step(update, "running"));
                        }
                    }
                    Some("tool_call_update") if is_preparation(update) => {}
                    Some("tool_call_update") => {
                        let state = match update["status"].as_str() {
                            Some("completed") => "done",
                            Some("failed") => "failed",
                            _ => return,
                        };
                        // A function that failed still counts as a completed step for the CLI.
                        if !functions::is_ours(update) {
                            turn.failed = state == "failed";
                        }
                        job.step(&step(update, state));
                    }
                    _ => {}
                }
            }
            Some("session/request_permission") => {
                let answer = if job.cancel.is_cancelled() {
                    None
                } else if functions::is_ours(&params["toolCall"]) {
                    // `functions::carry_out` asks if it has to.
                    Some(true)
                } else {
                    let (title, detail) = question(&params["toolCall"]);
                    job.ask(&title, &detail)
                };
                let outcome = match answer.and_then(|allow| choice(&params["options"], allow)) {
                    Some(option) => json!({ "outcome": "selected", "optionId": option }),
                    None => json!({ "outcome": "cancelled" }),
                };
                let _ = self.send(json!({ "jsonrpc": "2.0", "id": message["id"], "result": { "outcome": outcome } }));
            }
            // A request for something this side never offered still needs an answer.
            Some(_) if !message["id"].is_null() => {
                let error = json!({ "code": -32601, "message": "Not supported" });
                let _ = self.send(json!({ "jsonrpc": "2.0", "id": message["id"], "error": error }));
            }
            _ => {}
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Once it has been waited for, its id may belong to someone else.
        if self.is_alive() {
            #[cfg(unix)]
            {
                use nix::sys::signal::{killpg, Signal};
                let _ = killpg(nix::unistd::Pid::from_raw(self.child.id() as i32), Signal::SIGKILL);
            }
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &self.child.id().to_string()]).output();
            }
        }
        let _ = self.child.wait();
    }
}

/// The option for this once. An answer never holds for later steps: without such an option it is
/// None, which counts as no.
fn choice(options: &Value, allow: bool) -> Option<&str> {
    let kind = if allow { "allow_once" } else { "reject_once" };
    options.as_array()?.iter().find(|o| o["kind"] == kind)?["optionId"].as_str()
}

fn command_line(call: &Value) -> Option<&str> {
    let input = &call["rawInput"];
    ["CommandLine", "command"].iter().find_map(|name| input[*name].as_str()).filter(|c| !c.trim().is_empty())
}

/// The files a step is about.
fn files(call: &Value) -> Vec<&str> {
    let mut files: Vec<&str> = Vec::new();
    for list in [&call["locations"], &call["content"]] {
        for path in list.as_array().into_iter().flatten().filter_map(|item| item["path"].as_str()) {
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

/// What the user is asked: the exact command, or everything known about another step.
fn question(call: &Value) -> (String, String) {
    if let Some(command) = command_line(call) {
        return ("Run a command".to_string(), command.to_string());
    }
    let title = match call["kind"].as_str() {
        Some("edit") => "Change a file",
        Some("delete") => "Delete a file",
        Some("move") => "Move a file",
        Some("fetch") => "Open a web address",
        _ => "Allow a step",
    };
    let mut detail = call["title"].as_str().unwrap_or_default().to_string();
    let files = files(call);
    if files.is_empty() && !call["rawInput"].is_null() {
        detail = format!("{detail}\n{}", call["rawInput"]);
    }
    for file in files {
        if !detail.contains(file) {
            detail = format!("{detail}\n{file}");
        }
    }
    (title.to_string(), detail.trim().to_string())
}

/// Reading the skill or a description of the functions, which the user didn't ask for.
fn is_preparation(call: &Value) -> bool {
    let files = files(call);
    call["kind"] == "read" && !files.is_empty() && files.iter().all(|file| {
        let file = file.replace('\\', "/");
        ["skills", "mcp"].iter().any(|folder| file.contains(&format!("/{folder}/{}/", functions::SERVER)))
    })
}

/// A step for the phone's list.
fn step(call: &Value, state: &str) -> Value {
    let summary = call["rawInput"]["toolSummary"].as_str().filter(|s| !s.trim().is_empty());
    let mut title = summary.or(call["title"].as_str()).unwrap_or("Working").to_string();
    let mut detail = if state == "running" {
        command_line(call).map(str::to_string).unwrap_or_else(|| files(call).join("\n"))
    } else {
        let parts = call["content"].as_array().into_iter().flatten();
        parts.filter_map(|p| p["content"]["text"].as_str()).collect::<Vec<_>>().join("\n")
    };
    if functions::is_ours(call) {
        // The outcome begins with a line for the user, such as "Clicked “Save”". The new screen
        // after it is for the CLI.
        let (outcome, more) = detail.split_once('\n').unwrap_or((&detail, ""));
        title = if state == "done" && !outcome.is_empty() { outcome.to_string() } else { functions::title(call) };
        detail = if more.contains(functions::SCREEN) { String::new() } else { more.to_string() };
    }
    json!({
        "key": call["toolCallId"].as_str().unwrap_or_default(),
        "title": title.chars().take(120).collect::<String>(),
        "detail": detail.trim().chars().take(MAX_DETAIL).collect::<String>(),
        "state": state,
    })
}

/// Without the Markdown that would be read aloud: links become their names, marks go.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text.trim();
    while let Some(open) = rest.find('[') {
        let (before, link) = rest.split_at(open);
        out.push_str(before);
        let parts = link.find("](").and_then(|middle| {
            let end = link[middle..].find(')')? + middle;
            let name = &link[1..middle];
            (!name.contains(['[', '\n'])).then_some((name, end + 1))
        });
        match parts {
            Some((name, end)) => {
                out.push_str(name);
                rest = &link[end..];
            }
            None => {
                out.push('[');
                rest = &link[1..];
            }
        }
    }
    out.push_str(rest);
    out.replace("**", "").replace('`', "").trim().to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::super::testing::fake_desktop;
    use super::super::{Cancel, Desktop};
    use super::*;
    use std::sync::Arc;

    const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/agent/tools/fake_agy.sh");

    fn antigravity() -> Antigravity {
        Antigravity::with(Some(FAKE.into()), None)
    }

    /// Runs `work` with a user who gives `answer`; returns what was asked and which steps came.
    fn watched(answer: Option<bool>, work: impl FnOnce(&Job) -> Outcome) -> (Outcome, Vec<(String, String)>, Vec<Value>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let steps = Arc::new(Mutex::new(Vec::new()));
        let (a, s) = (asked.clone(), steps.clone());
        let job = Job::new(
            Arc::default(),
            move |_, step| s.lock().unwrap().extend(step.cloned()),
            move |title, detail| {
                a.lock().unwrap().push((title.to_string(), detail.to_string()));
                answer
            },
        );
        let outcome = work(&job);
        let result = (outcome, asked.lock().unwrap().clone(), steps.lock().unwrap().clone());
        result
    }

    #[test]
    fn an_allowed_command_is_shown_exactly_and_the_answer_is_speakable() {
        let (r, asked, steps) = watched(Some(true), |job| antigravity().ask("make a file", fake_desktop().as_ref(), job));
        assert_eq!((r.ok, r.text.as_str()), (true, "I created hello.txt with hi."));
        assert_eq!(asked, [("Run a command".to_string(), "echo hi > hello.txt".to_string())]);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0], json!({ "key": "c1", "title": "Create hello.txt", "detail": "echo hi > hello.txt", "state": "running" }));
        assert_eq!(steps[1], json!({ "key": "c1", "title": "Create hello.txt", "detail": "exit code 0", "state": "done" }));
    }

    #[test]
    fn a_refused_command_is_denied() {
        let (r, asked, steps) = watched(Some(false), |job| antigravity().ask("make a file", fake_desktop().as_ref(), job));
        assert_eq!((r.text.as_str(), asked.len()), ("I left it.", 1));
        assert_eq!(steps[1]["state"], "failed");
    }

    #[test]
    fn silence_after_a_no_is_no_success() {
        let (r, _, _) = watched(Some(false), |job| antigravity().ask("make a file quietly", fake_desktop().as_ref(), job));
        assert!(!r.ok, "{}", r.text);
    }

    #[test]
    fn a_yes_never_becomes_always() {
        let (r, asked, _) = watched(Some(true), |job| antigravity().ask("always only", fake_desktop().as_ref(), job));
        assert_eq!((r.text.as_str(), asked.len()), ("I left it.", 1));
    }

    #[test]
    fn its_own_functions_are_judged_by_the_rules_of_this_computer() {
        let (r, asked, steps) = watched(Some(true), |job| antigravity().ask("use a function", fake_desktop().as_ref(), job));
        assert_eq!((r.ok, asked.len()), (true, 0));
        assert_eq!((&steps[0]["title"], &steps[1]["title"]), (&json!("Opening Files"), &json!("Opened Files")));
        assert_eq!(steps.len(), 2, "reading the skill is no step");
        assert_eq!(steps[1]["detail"], "", "the screen is not for the user");
    }

    #[test]
    fn another_server_can_not_pass_as_ours() {
        let (r, asked, _) = watched(Some(false), |job| antigravity().ask("use another function", fake_desktop().as_ref(), job));
        assert_eq!((r.text.as_str(), asked.len()), ("I left it.", 1));
    }

    #[test]
    fn preparing_saves_the_first_request_the_start() {
        let a = antigravity();
        assert!(a.prepare(fake_desktop().as_ref(), &Job::for_tests()).ok);
        assert!(a.prepare(fake_desktop().as_ref(), &Job::for_tests()).ok, "twice does no harm");
        assert_eq!(a.ask("one", fake_desktop().as_ref(), &Job::for_tests()).text, "Request 3", "the same conversation");
    }

    #[test]
    fn the_skill_is_put_where_the_cli_looks() {
        let data = std::env::temp_dir().join(format!("socklink-skill-{}", std::process::id()));
        for _ in 0..2 {
            let folder = install_skill(&data).unwrap();
            let file = folder.join(".agents/skills/socklink/SKILL.md");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), SKILL);
            std::fs::write(file, "an older version").unwrap();
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn it_keeps_running_between_requests() {
        let a = antigravity();
        assert_eq!(a.ask("one", fake_desktop().as_ref(), &Job::for_tests()).text, "Request 3", "after initialize and session/new");
        assert_eq!(a.ask("two", fake_desktop().as_ref(), &Job::for_tests()).text, "Request 4", "in the same conversation");
    }

    #[test]
    fn cancelling_stops_it_and_the_next_request_works() {
        let a = antigravity();
        let cancel = Arc::<Cancel>::default();
        let job = Job::new(cancel.clone(), |_, _| {}, |_, _| None);
        let started = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            cancel.cancel();
        });
        let r = a.ask("take forever", fake_desktop().as_ref(), &job);
        assert_eq!(r.data["reason"], "cancelled");
        assert!(started.elapsed() < WIND_DOWN);
        assert!(a.ask("again", fake_desktop().as_ref(), &Job::for_tests()).ok);
    }

    #[test]
    fn a_crash_is_reported_and_the_next_request_starts_afresh() {
        let a = antigravity();
        let r = a.ask("crash", fake_desktop().as_ref(), &Job::for_tests());
        assert_eq!((r.ok, r.text.as_str()), (false, "Antigravity ended unexpectedly"));
        assert_eq!(a.ask("again", fake_desktop().as_ref(), &Job::for_tests()).text, "Request 3");
    }

    #[test]
    fn it_ends_with_the_connection() {
        let a = antigravity();
        a.ask("one", fake_desktop().as_ref(), &Job::for_tests());
        let pid = a.client.lock().unwrap().as_ref().unwrap().child.id();
        drop(a);
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn says_whether_it_can_be_used() {
        let ready = antigravity().status(&Job::for_tests());
        assert_eq!((ready.ok, ready.data), (true, json!({ "installed": true, "signed_in": true, "version": "9.9.9" })));
        let missing = Antigravity::with(None, None);
        assert_eq!(missing.status(&Job::for_tests()).data["installed"], false);
        assert_eq!(missing.ask("one", fake_desktop().as_ref(), &Job::for_tests()).data["reason"], "not_installed");
    }

    #[test]
    fn signed_out_is_told_apart_and_signing_in_works() {
        let link = std::env::temp_dir().join(format!("agy-{}-signed-out", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(FAKE, &link).unwrap();
        let a = Antigravity::with(Some(link.clone()), None);
        let status = a.status(&Job::for_tests());
        assert_eq!((status.ok, &status.data["signed_in"]), (true, &json!(false)));
        assert_eq!(a.ask("one", fake_desktop().as_ref(), &Job::for_tests()).data["reason"], "signed_out");
        assert!(a.sign_in(fake_desktop().as_ref(), &Job::for_tests()).ok);
        std::fs::remove_file(&link).unwrap();
    }

    #[test]
    fn questions_about_other_steps_name_what_they_touch() {
        let edit = json!({ "kind": "edit", "title": "Edit notes.txt", "locations": [{ "path": "/home/me/notes.txt" }] });
        assert_eq!(question(&edit), ("Change a file".to_string(), "Edit notes.txt\n/home/me/notes.txt".to_string()));
        let other = json!({ "kind": "other", "title": "Do it", "rawInput": { "target": "x" } });
        assert_eq!(question(&other), ("Allow a step".to_string(), "Do it\n{\"target\":\"x\"}".to_string()));
    }

    #[test]
    fn markdown_is_not_read_aloud() {
        assert_eq!(plain("See [a](b) and [c] in `d` (e)."), "See a and [c] in d (e).");
        assert_eq!(plain("[ü](x) [half](open"), "ü [half](open");
    }

    /// The real CLI with the real desktop. What may be done is in SOCKLINK_TEST_PROMPTS, one
    /// request per line; every question is answered with no, or with yes if SOCKLINK_TEST_ANSWER
    /// says so, which is for a desktop where nothing can go wrong. Needs a built `socklink`:
    /// `cargo test --lib real_requests -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_requests() {
        let program = concat!(env!("CARGO_MANIFEST_DIR"), "/target/debug/socklink");
        let a = Antigravity::with(find(), Some(program.into()));
        let desktop = Desktop::open();
        let begun = Instant::now();
        let job = || {
            Job::new(
                Arc::default(),
                move |text, step| match step {
                    Some(s) => println!("{:6.1} {} {} | {}", begun.elapsed().as_secs_f32(), s["state"], s["title"], s["detail"]),
                    None => println!("{:6.1} {text}", begun.elapsed().as_secs_f32()),
                },
                move |title, detail| {
                    println!("{:6.1} ASKED {title}: {detail}", begun.elapsed().as_secs_f32());
                    Some(std::env::var("SOCKLINK_TEST_ANSWER").is_ok_and(|a| a == "yes"))
                },
            )
        };
        println!("{} in {:.1}", a.prepare(desktop.as_ref(), &job()).text, begun.elapsed().as_secs_f32());
        for prompt in std::env::var("SOCKLINK_TEST_PROMPTS").unwrap_or("Which windows are open?".to_string()).lines() {
            let started = Instant::now();
            println!(">>> {prompt}");
            let r = a.ask(prompt, desktop.as_ref(), &job());
            println!("<<< {:.1}s {} {}", started.elapsed().as_secs_f32(), r.ok, r.text);
        }
    }

    /// The real CLI, only looking: `cargo test --lib real_status -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_status() {
        let r = Antigravity::new().status(&Job::for_tests());
        println!("{} {}", r.text, r.data);
    }
}
