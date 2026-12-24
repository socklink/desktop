//! One agent connection: takes calls, asks for approval, reports exactly one result per call.
//!
//! The reader thread never waits for a call, so cancelling works at any moment. Calls that use
//! the screen run one after another on their own thread, in the order they came; each of the
//! others gets a thread.

use super::policy::Typed;
use super::protocol::{Call, FromPhone, Outcome, ToPhone, PROTOCOL};
use super::tools::{allowed, Cancel, Job, Tools};
use rand::RngExt as _;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_LINE: u64 = 64 * 1024;
const MAX_CALLS: usize = 16;
/// The phone gives up on a call after 45 seconds without a message, but the desktop's own
/// permission dialog may take longer.
const SIGN_OF_LIFE: Duration = Duration::from_secs(15);
/// After this long a call counts as stuck, and the phone may give up on it.
const STUCK: Duration = Duration::from_secs(180);

/// Serves a connection that has passed authentication, until it closes. `authorized` is asked
/// again for every message, because access can be withdrawn at any time.
pub fn serve(
    reader: BufReader<TcpStream>,
    stream: TcpStream,
    tools: Arc<dyn Tools>,
    authorized: impl Fn() -> bool,
) -> Result<(), String> {
    serve_with(reader, stream, tools, authorized, SIGN_OF_LIFE)
}

fn serve_with(
    mut reader: BufReader<TcpStream>,
    stream: TcpStream,
    tools: Arc<dyn Tools>,
    authorized: impl Fn() -> bool,
    sign_of_life: Duration,
) -> Result<(), String> {
    let (out, lines) = mpsc::channel::<String>();
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        for line in lines {
            if writer.write_all(line.as_bytes()).is_err() {
                break;
            }
        }
        // Also wakes the reader when the phone can't be written to.
        let _ = writer.shutdown(Shutdown::Both);
    });

    let connection = Arc::new(Connection { out, calls: Mutex::default() });
    connection.send(&ToPhone::Hello {
        protocol: PROTOCOL,
        os: std::env::consts::OS,
        tools: tools.names(),
        ui_tree: tools.ui_tree(),
    });
    let screen = start_screen_thread(connection.clone(), tools.clone());
    // Dropped when this function ends, which ends the thread.
    let (_open, closed) = mpsc::channel::<()>();
    let waiting = connection.clone();
    std::thread::spawn(move || {
        while closed.recv_timeout(sign_of_life) == Err(mpsc::RecvTimeoutError::Timeout) {
            waiting.show_life();
        }
    });

    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut reader).take(MAX_LINE + 1).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(n) if n as u64 > MAX_LINE => break,
            Ok(_) => {}
        }
        if !authorized() {
            break;
        }
        match read_message(&line) {
            Some(FromPhone::Call { id, tool, args }) => connection.call(id, &tool, &args, &tools, &screen),
            Some(FromPhone::Approve { id, approval, allow }) => connection.answer(id, &approval, allow),
            Some(FromPhone::Cancel { id }) => connection.cancel(id),
            None => {}
        }
    }
    connection.cancel_all();
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

/// None for anything that isn't an agent message; such lines are skipped. A call that can't be
/// read still needs its result, so it becomes one without a tool.
fn read_message(line: &[u8]) -> Option<FromPhone> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let id = value.get("id").and_then(Value::as_u64);
    let is_call = value.get("type").and_then(Value::as_str) == Some("call");
    match serde_json::from_value(value) {
        Ok(message) => Some(message),
        Err(_) if is_call => Some(FromPhone::Call { id: id?, tool: String::new(), args: Value::Null }),
        Err(_) => None,
    }
}

struct Connection {
    out: mpsc::Sender<String>,
    /// Calls without a result yet. Whoever removes one sends its result.
    calls: Mutex<HashMap<u64, Active>>,
}

struct Active {
    cancel: Arc<Cancel>,
    /// When it came, or when the user answered its question.
    since: Instant,
    approval: Option<Approval>,
}

struct Approval {
    nonce: String,
    answer: mpsc::Sender<bool>,
}

/// A call on its way.
struct Task {
    id: u64,
    call: Call,
    cancel: Arc<Cancel>,
}

impl Connection {
    fn send(&self, message: &ToPhone) {
        if let Ok(mut line) = serde_json::to_string(message) {
            line.push('\n');
            let _ = self.out.send(line);
        }
    }

    fn call(self: &Arc<Self>, id: u64, tool: &str, args: &Value, tools: &Arc<dyn Tools>, screen: &mpsc::Sender<Task>) {
        let cancel = Arc::<Cancel>::default();
        let busy = {
            let mut calls = self.calls.lock().unwrap();
            if calls.contains_key(&id) {
                // A second result would be taken for the first call's.
                eprintln!("[agent] ignored a second call {id} while the first is running");
                return;
            }
            let busy = calls.len() >= MAX_CALLS;
            calls.insert(id, Active { cancel: cancel.clone(), since: Instant::now(), approval: None });
            busy
        };
        if busy {
            return self.finish(id, &cancel, Outcome::failed("Too many things at once"));
        }
        let call = match Call::parse(tool, args) {
            Ok(call) => call,
            Err(e) => return self.finish(id, &cancel, Outcome::failed(e)),
        };
        let task = Task { id, call, cancel };
        if task.call.uses_screen() {
            let _ = screen.send(task);
        } else {
            let (connection, tools) = (self.clone(), tools.clone());
            std::thread::spawn(move || connection.perform(&task, tools.as_ref(), ""));
        }
    }

    /// Decides, asks if needed, and runs. True when the call was carried out.
    fn perform(self: &Arc<Self>, task: &Task, tools: &dyn Tools, typed: &str) -> bool {
        let steps = || -> Result<Outcome, Outcome> {
            if task.cancel.is_cancelled() {
                return Err(Outcome::cancelled());
            }
            allowed(&task.call, typed, tools, |title, detail| self.ask(task.id, &task.cancel, title, detail))?;
            Ok(tools.run(&task.call, &self.job(task)))
        };
        // A bug in one tool must not leave the phone waiting, or stop the screen thread.
        let result = catch_unwind(AssertUnwindSafe(steps)).unwrap_or_else(|_| Err(Outcome::failed("Something went wrong on the computer")));
        let (done, outcome) = match result {
            Ok(outcome) => (outcome.ok, outcome),
            Err(outcome) => (false, outcome),
        };
        self.finish(task.id, &task.cancel, outcome);
        done
    }

    fn job(self: &Arc<Self>, task: &Task) -> Job {
        let (out, id) = (self.out.clone(), task.id);
        let cancel = task.cancel.clone();
        let report = move |text: &str, step: Option<&Value>| {
            if cancel.is_cancelled() {
                return;
            }
            if let Ok(line) = serde_json::to_string(&ToPhone::Progress { id, text, step }) {
                let _ = out.send(line + "\n");
            }
        };
        let (connection, cancel) = (self.clone(), task.cancel.clone());
        Job::new(task.cancel.clone(), report, move |title, detail| connection.ask(id, &cancel, title, detail))
    }

    /// Waits for the user. None when the call was cancelled meanwhile.
    fn ask(&self, id: u64, cancel: &Arc<Cancel>, title: &str, detail: &str) -> Option<bool> {
        let nonce: String = rand::rng().sample_iter(&rand::distr::Alphanumeric).take(32).map(char::from).collect();
        let (answer, answered) = mpsc::channel();
        {
            let mut calls = self.calls.lock().unwrap();
            let active = calls.get_mut(&id).filter(|a| Arc::ptr_eq(&a.cancel, cancel))?;
            active.approval = Some(Approval { nonce: nonce.clone(), answer });
        }
        self.send(&ToPhone::NeedsApproval { id, approval: &nonce, title, detail });
        answered.recv().ok()
    }

    /// Only the nonce of this very call counts, and only once.
    fn answer(&self, id: u64, nonce: &str, allow: bool) {
        let mut calls = self.calls.lock().unwrap();
        let Some(active) = calls.get_mut(&id) else { return };
        if active.approval.as_ref().is_some_and(|a| same(a.nonce.as_bytes(), nonce.as_bytes())) {
            if let Some(approval) = active.approval.take() {
                active.since = Instant::now();
                let _ = approval.answer.send(allow);
            }
        }
    }

    /// Not for a call with an open question: any message about it takes the question off the
    /// phone's screen. Sent under the lock, so that none can slip in after the question.
    fn show_life(&self) {
        let calls = self.calls.lock().unwrap();
        for (id, active) in calls.iter() {
            if active.approval.is_none() && active.since.elapsed() < STUCK {
                self.send(&ToPhone::Progress { id: *id, text: "Still working", step: None });
            }
        }
    }

    fn cancel(&self, id: u64) {
        let Some(active) = self.calls.lock().unwrap().remove(&id) else { return };
        active.cancel.cancel();
        self.send_result(id, &Outcome::cancelled());
    }

    fn cancel_all(&self) {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        calls.values().for_each(|active| active.cancel.cancel());
    }

    /// Sends the result unless the call already has one.
    fn finish(&self, id: u64, cancel: &Arc<Cancel>, outcome: Outcome) {
        {
            let mut calls = self.calls.lock().unwrap();
            // After a cancel the phone may have given the number to another call.
            if !calls.get(&id).is_some_and(|a| Arc::ptr_eq(&a.cancel, cancel)) {
                return;
            }
            calls.remove(&id);
        }
        self.send_result(id, &outcome);
    }

    fn send_result(&self, id: u64, outcome: &Outcome) {
        self.send(&ToPhone::Result { id, ok: outcome.ok, text: &outcome.text, data: &outcome.data });
    }
}

/// Runs the calls that use the screen, and remembers what was typed but not submitted.
fn start_screen_thread(connection: Arc<Connection>, tools: Arc<dyn Tools>) -> mpsc::Sender<Task> {
    let (queue, tasks) = mpsc::channel::<Task>();
    std::thread::spawn(move || {
        let mut typed = Typed::default();
        for task in tasks {
            let before = typed.start(&task.call);
            let done = connection.perform(&task, tools.as_ref(), &before);
            typed.finish(&task.call, done);
        }
    });
    queue
}

/// Compares secrets in the same time whatever they hold.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::super::protocol::{Button, ElementRef, Target};
    use super::super::testing::*;
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A connected phone that has read the hello.
    fn phone() -> Phone {
        let (mut phone, _) = phone_with_access();
        assert_eq!(phone.answer()["type"], "hello");
        phone
    }

    fn phone_with_access() -> (Phone, Arc<AtomicBool>) {
        phone_with(SIGN_OF_LIFE)
    }

    fn phone_with(sign_of_life: Duration) -> (Phone, Arc<AtomicBool>) {
        let (phone, computer) = connect();
        let access = Arc::new(AtomicBool::new(true));
        let allowed = access.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(computer.try_clone().unwrap());
            serve_with(reader, computer, fake_desktop(), || allowed.load(Ordering::SeqCst), sign_of_life)
        });
        (Phone::new(phone), access)
    }

    fn typed(text: &str) -> Call {
        Call::TypeText { text: text.to_string(), element: None }
    }

    #[test]
    fn says_hello_first() {
        let (mut p, _) = phone_with_access();
        let hello = p.next().unwrap();
        assert_eq!(hello["protocol"], 1);
        assert_eq!(hello["os"], std::env::consts::OS);
        assert_eq!(hello["tools"], json!(["run_command", "click"]));
        assert_eq!(hello["ui_tree"], true);
    }

    #[cfg(unix)]
    #[test]
    fn read_only_commands_run_without_asking() {
        let mut p = phone();
        p.call(1, "run_command", json!({ "command": "uname" }));
        let r = p.answer();
        assert_eq!((&r["type"], &r["id"], &r["ok"], &r["data"]["exit_code"]), (&json!("result"), &json!(1), &json!(true), &json!(0)));
        p.call(2, "lookup", json!({ "topic": "date" }));
        assert_eq!(p.answer()["ok"], true);
    }

    #[cfg(unix)]
    #[test]
    fn an_approved_command_runs_once_and_exactly_as_shown() {
        let mut p = phone();
        let command = "echo approved-once; echo '$HOME'";
        p.call(7, "run_command", json!({ "command": command }));
        let ask = p.answer();
        assert_eq!((&ask["type"], &ask["id"]), (&json!("needs_approval"), &json!(7)));
        assert_eq!((&ask["title"], &ask["detail"]), (&json!("Run a command"), &json!(command)));
        let call = Call::RunCommand { command: command.to_string() };
        assert_eq!(was_done(&call), 0, "nothing runs before the answer");
        let nonce = ask["approval"].as_str().unwrap().to_string();
        p.approve(7, &nonce, true);
        let r = p.answer();
        assert_eq!((&r["ok"], &r["text"]), (&json!(true), &json!("approved-once\n$HOME")));

        // The same nonce again, for the finished call and for the next one.
        p.approve(7, &nonce, true);
        p.call(8, "run_command", json!({ "command": command }));
        let next = p.answer();
        assert_ne!(next["approval"], json!(nonce));
        p.approve(8, &nonce, true);
        assert!(p.is_silent(), "a used nonce opens nothing");
        assert_eq!(was_done(&call), 1);
    }

    #[test]
    fn wrong_nonces_and_other_calls_nonces_do_nothing() {
        let mut p = phone();
        p.call(1, "run_command", json!({ "command": "echo first-wrong" }));
        let first = p.answer()["approval"].as_str().unwrap().to_string();
        p.call(2, "run_command", json!({ "command": "echo second-wrong" }));
        let second = p.answer()["approval"].as_str().unwrap().to_string();
        p.approve(1, "", true);
        p.approve(1, &"x".repeat(first.len()), true);
        p.approve(1, &second, true);
        p.approve(2, &first, true);
        p.approve(99, &first, true);
        p.call(1, "run_command", json!({ "command": "echo swapped-in" }));
        assert!(p.is_silent());
        for c in ["echo first-wrong", "echo second-wrong", "echo swapped-in"] {
            assert_eq!(was_done(&Call::RunCommand { command: c.to_string() }), 0, "{c}");
        }
        p.approve(1, &first, false);
        let r = p.answer();
        assert_eq!((&r["id"], &r["ok"], &r["data"]["reason"]), (&json!(1), &json!(false), &json!("refused")));
        // A refusal is final too.
        p.approve(1, &first, true);
        assert!(p.is_silent());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancel_stops_the_process_and_its_children_at_once() {
        let mut p = phone();
        p.call(1, "run_command", json!({ "command": "sleep 611.25 & sleep 612.25; echo never" }));
        let nonce = p.answer()["approval"].as_str().unwrap().to_string();
        p.approve(1, &nonce, true);
        assert!(eventually(|| is_running("611.25") && is_running("612.25")));
        let started = Instant::now();
        p.send(json!({ "type": "cancel", "id": 1 }));
        let r = p.answer();
        assert_eq!((&r["id"], &r["ok"], &r["data"]["reason"]), (&json!(1), &json!(false), &json!("cancelled")));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(eventually(|| !is_running("611.25") && !is_running("612.25")));
        p.send(json!({ "type": "cancel", "id": 1 }));
        assert!(p.is_silent(), "one result only");
    }

    #[test]
    fn cancel_ends_a_waiting_approval() {
        let mut p = phone();
        p.call(1, "run_command", json!({ "command": "echo cancelled-while-waiting" }));
        let nonce = p.answer()["approval"].as_str().unwrap().to_string();
        p.send(json!({ "type": "cancel", "id": 1 }));
        assert_eq!(p.answer()["data"]["reason"], "cancelled");
        p.approve(1, &nonce, true);
        assert!(p.is_silent());
        assert_eq!(was_done(&Call::RunCommand { command: "echo cancelled-while-waiting".to_string() }), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lost_connection_stops_everything() {
        let mut p = phone();
        p.call(1, "run_command", json!({ "command": "sleep 613.25" }));
        let nonce = p.answer()["approval"].as_str().unwrap().to_string();
        p.approve(1, &nonce, true);
        assert!(eventually(|| is_running("613.25")));
        p.stream.shutdown(Shutdown::Both).unwrap();
        assert!(eventually(|| !is_running("613.25")));
    }

    #[test]
    fn access_is_checked_for_every_message() {
        let (mut p, access) = phone_with_access();
        p.answer();
        p.call(1, "lookup", json!({ "topic": "date" }));
        assert_eq!(p.answer()["ok"], true);
        access.store(false, Ordering::SeqCst);
        p.call(2, "lookup", json!({ "topic": "date" }));
        assert!(p.next().is_none(), "closed without an answer");
    }

    #[test]
    fn every_call_gets_exactly_one_result() {
        let mut p = phone();
        p.call(1, "no_such_tool", json!({}));
        p.call(2, "click", json!({ "x": "left" }));
        p.call(3, "open_app", json!({ "name": "this tool panics" }));
        p.send(json!({ "type": "call", "id": 4, "tool": 5 }));
        p.call(5, "scroll", json!({ "direction": "up" }));
        p.call(6, "scroll", json!({ "direction": "up" }));
        p.call(7, "click", json!({ "x": 1, "y": 2 }));
        p.send(json!({ "type": "cancel", "id": 6 }));
        p.send(json!({ "type": "nonsense" }));
        p.send(json!("not even an object"));
        let mut results = HashMap::new();
        for _ in 0..7 {
            let r = p.answer();
            assert_eq!(r["type"], "result");
            assert!(results.insert(r["id"].as_u64().unwrap(), r["ok"].as_bool().unwrap()).is_none(), "{r}");
        }
        assert_eq!(results, HashMap::from([(1, false), (2, false), (3, false), (4, false), (5, true), (6, false), (7, true)]));
        assert!(p.is_silent());
    }

    #[test]
    fn slow_and_queued_calls_show_life_but_open_questions_stay_untouched() {
        let (mut p, _) = phone_with(Duration::from_millis(50));
        assert_eq!(p.answer()["type"], "hello");
        // The fake scroll takes 400 ms and the click waits behind it.
        p.call(1, "scroll", json!({ "direction": "down", "amount": 1 }));
        p.call(2, "click", json!({ "x": 641, "y": 2 }));
        let mut alive = [0, 0];
        loop {
            let m = p.next().unwrap();
            let id = m["id"].as_u64().unwrap() as usize;
            match m["type"].as_str().unwrap() {
                "progress" => alive[id - 1] += 1,
                _ if id == 2 => break,
                _ => {}
            }
        }
        assert!(alive.iter().all(|n| *n >= 2), "{alive:?}");

        p.call(3, "run_command", json!({ "command": "echo alive; true" }));
        let question = p.answer();
        assert_eq!(question["type"], "needs_approval");
        assert!(p.is_silent(), "a progress would take the question off the phone's screen");
        p.approve(3, question["approval"].as_str().unwrap(), true);
        assert_eq!(p.answer()["type"], "result");
        assert!(p.is_silent(), "nothing after the result");
    }

    #[test]
    fn too_many_calls_are_turned_away() {
        let mut p = phone();
        for id in 0..MAX_CALLS as u64 {
            p.call(id, "run_command", json!({ "command": "echo waiting" }));
            assert_eq!(p.answer()["type"], "needs_approval");
        }
        p.call(99, "run_command", json!({ "command": "echo waiting" }));
        let r = p.answer();
        assert_eq!((&r["id"], &r["ok"]), (&json!(99), &json!(false)));
    }

    #[test]
    fn enter_asks_after_typing_until_it_was_submitted() {
        let mut p = phone();
        p.call(1, "press_key", json!({ "key": "Enter" }));
        assert_eq!(p.answer()["ok"], true, "nothing was typed");
        p.call(2, "type_text", json!({ "text": "rm -rf " }));
        assert_eq!(p.answer()["ok"], true);
        p.call(3, "type_text", json!({ "text": "enter-asks" }));
        assert_eq!(p.answer()["ok"], true);
        for (id, allow) in [(4, false), (5, true)] {
            p.call(id, "press_key", json!({ "key": "ctrl+m" }));
            let ask = p.answer();
            assert_eq!((&ask["type"], &ask["detail"]), (&json!("needs_approval"), &json!("rm -rf enter-asks")));
            p.approve(id, ask["approval"].as_str().unwrap(), allow);
            assert_eq!(p.answer()["ok"], allow);
        }
        p.call(6, "press_key", json!({ "key": "Enter" }));
        assert_eq!(p.answer()["ok"], true, "it was submitted");
    }

    #[test]
    fn typing_and_enter_sent_together_still_ask() {
        let mut p = phone();
        p.call(1, "type_text", json!({ "text": "sent-together" }));
        p.call(2, "press_key", json!({ "key": "Enter" }));
        assert_eq!(p.answer()["id"], 1);
        assert_eq!(p.answer()["type"], "needs_approval");
    }

    #[test]
    fn a_line_break_asks_and_what_follows_it_waits() {
        let mut p = phone();
        p.call(1, "type_text", json!({ "text": "one\ntwo-waits" }));
        let ask = p.answer();
        assert_eq!(ask["detail"], "one\ntwo-waits");
        assert_eq!(was_done(&typed("one\ntwo-waits")), 0);
        p.approve(1, ask["approval"].as_str().unwrap(), true);
        assert_eq!(p.answer()["ok"], true);
        p.call(2, "press_key", json!({ "key": "Return" }));
        assert_eq!(p.answer()["detail"], "two-waits");
    }

    #[test]
    fn risky_elements_ask_and_old_ones_are_stale() {
        let mut p = phone();
        let click = |element| Call::Click {
            target: Target::Element(ElementRef { snapshot: 1, element }),
            button: Button::Left,
            count: 1,
        };
        p.call(1, "click", json!({ "snapshot": 1, "element": 1 }));
        assert_eq!(p.answer()["ok"], true);
        p.call(2, "click", json!({ "snapshot": 1, "element": 2 }));
        let ask = p.answer();
        assert_eq!((&ask["title"], &ask["detail"]), (&json!("Press a button"), &json!("Delete file")));
        p.approve(2, ask["approval"].as_str().unwrap(), false);
        assert_eq!(p.answer()["data"]["reason"], "refused");
        assert_eq!((was_done(&click(1)), was_done(&click(2))), (1, 0));
        p.call(3, "click", json!({ "snapshot": 0, "element": 1 }));
        assert_eq!(p.answer()["data"]["reason"], "stale");
        p.call(4, "type_text", json!({ "text": "x", "snapshot": 1, "element": 77 }));
        assert_eq!(p.answer()["data"]["reason"], "stale");
    }

    #[test]
    fn an_endless_line_closes_the_connection() {
        let mut p = phone();
        let _ = p.stream.write_all(&vec![b'a'; MAX_LINE as usize + 10]);
        assert!(p.next().is_none());
    }
}
