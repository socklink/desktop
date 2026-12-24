//! Starting programs so that they can always be stopped: with a time limit, no input and a
//! process group of their own.

use super::{Cancel, Job};
use crate::agent::policy;
use crate::agent::protocol::Outcome;
use serde_json::json;
use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TIME_LIMIT: Duration = Duration::from_secs(20);
const MAX_OUTPUT: usize = 4000;
/// How long to wait for the last output when something keeps running in the background.
const LAST_OUTPUT: Duration = Duration::from_millis(300);

pub struct Finished {
    pub output: String,
    /// The output was longer than what is returned.
    pub cut: bool,
    /// None when a signal ended it, or the time limit.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

/// Runs a command the user approved, or one of the read-only ones.
pub fn run(command: &str, job: &Job) -> Outcome {
    let mut program = match policy::read_only(command) {
        Some(argv) => {
            let mut c = Command::new(argv[0]);
            c.args(&argv[1..]);
            c
        }
        None => shell(command),
    };
    if let Some(home) = home() {
        program.current_dir(home);
    }
    job.progress("Running the command");
    let done = match execute(program, &job.cancel, TIME_LIMIT) {
        Ok(done) => done,
        Err(e) => return Outcome::failed(e),
    };
    let mut text = done.output.trim_end().to_string();
    let mut note = |line: String| {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
    };
    if done.cut {
        note("[more output was left out]".to_string());
    }
    match done.exit_code {
        _ if done.timed_out => note(format!("[stopped after {} seconds]", TIME_LIMIT.as_secs())),
        Some(0) => {}
        Some(code) => note(format!("[exit code {code}]")),
        None => note("[it was stopped by a signal]".to_string()),
    }
    if text.is_empty() {
        text = "Done, with no output".to_string();
    }
    let data = json!({
        "exit_code": done.exit_code,
        "output": done.output,
        "truncated": done.cut,
        "timed_out": done.timed_out,
    });
    Outcome { ok: done.exit_code == Some(0), text, data }
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(command);
    c
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new("cmd");
    // cmd does its own quoting, so the command goes in as it is.
    c.raw_arg("/D /S /C \"").raw_arg(command).raw_arg("\"");
    c
}

pub fn home() -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name).map(std::path::PathBuf::from).filter(|p| p.is_dir())
}

/// The output of a fixed program, or None when it is missing, fails or was cancelled.
pub fn read(argv: &[&str], cancel: &Cancel) -> Option<String> {
    let mut c = Command::new(argv[0]);
    c.args(&argv[1..]);
    let done = execute(c, cancel, Duration::from_secs(8)).ok()?;
    (done.exit_code == Some(0)).then_some(done.output)
}

/// All of a fixed program's output, for lists that may be long. Empty when it fails.
#[cfg(target_os = "windows")]
pub fn output_of(argv: &[&str]) -> String {
    let out = Command::new(argv[0]).args(&argv[1..]).stdin(Stdio::null()).output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
}

/// Runs a program to its end, its time limit or its cancellation, whichever comes first.
pub fn execute(mut program: Command, cancel: &Cancel, limit: Duration) -> Result<Finished, String> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut program, 0);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut program, CREATE_NO_WINDOW);
    }
    program.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cancel.start(&mut program)?;

    let output = Arc::new(Mutex::new(Vec::new()));
    let readers = [
        collect(child.stdout.take(), output.clone()),
        collect(child.stderr.take(), output.clone()),
    ];

    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    let status: ExitStatus = loop {
        if let Some(status) = cancel.try_wait(&mut child)? {
            break status;
        }
        if !timed_out && Instant::now() >= deadline {
            timed_out = true;
            cancel.kill_child();
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    if cancel.is_cancelled() {
        return Err("Cancelled".to_string());
    }
    let last = Instant::now() + LAST_OUTPUT;
    while readers.iter().any(|r| !r.is_finished()) && Instant::now() < last {
        std::thread::sleep(Duration::from_millis(5));
    }

    let bytes = output.lock().unwrap();
    let cut = bytes.len() > MAX_OUTPUT;
    Ok(Finished {
        output: text_within(&bytes, MAX_OUTPUT),
        cut,
        exit_code: status.code().filter(|_| !timed_out),
        timed_out,
    })
}

/// Keeps the beginning and reads on, so a chatty program neither blocks nor fills the memory.
fn collect(pipe: Option<impl Read + Send + 'static>, into: Arc<Mutex<Vec<u8>>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut buffer = [0u8; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut buffer) {
            let mut kept = into.lock().unwrap();
            let room = (MAX_OUTPUT + 1).saturating_sub(kept.len());
            kept.extend_from_slice(&buffer[..n.min(room)]);
        }
    })
}

/// At most `max` bytes of valid UTF-8, never half a character at the end.
fn text_within(bytes: &[u8], max: usize) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(max)]);
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = &text[..end];
    if bytes.len() > max { text.trim_end_matches('\u{fffd}') } else { text }.to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run_it(command: &str) -> Outcome {
        run(command, &Job::for_tests())
    }

    #[test]
    fn reports_output_and_exit_code() {
        let r = run_it("echo out; echo err >&2; exit 3");
        assert!(!r.ok);
        assert_eq!(r.data["exit_code"], 3);
        assert!(r.text.contains("out") && r.text.contains("err") && r.text.contains("[exit code 3]"), "{}", r.text);
        let r = run_it("true");
        assert!(r.ok && r.data["exit_code"] == 0 && r.text == "Done, with no output");
    }

    #[test]
    fn input_is_closed() {
        let r = run_it("cat; echo end");
        assert_eq!(r.text, "end");
    }

    #[test]
    fn output_is_capped_without_breaking_characters() {
        let r = run_it("yes é | head -c 200000");
        let output = r.data["output"].as_str().unwrap();
        assert!(output.len() <= MAX_OUTPUT && output.len() > MAX_OUTPUT - 4, "{}", output.len());
        assert!(!output.contains('\u{fffd}'));
        assert_eq!(r.data["truncated"], true);
        assert_eq!(text_within(&[0xff; 9000], MAX_OUTPUT).len() <= MAX_OUTPUT, true);
    }

    #[test]
    fn the_time_limit_stops_the_whole_group() {
        let started = Instant::now();
        let mut c = Command::new("sh");
        c.arg("-c").arg("sleep 600.125 & sleep 600.125; echo never");
        let done = execute(c, &Cancel::default(), Duration::from_millis(200)).unwrap();
        assert!(done.timed_out && done.exit_code.is_none() && done.output.is_empty());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn something_left_in_the_background_does_not_hold_the_result() {
        let started = Instant::now();
        assert_eq!(run_it("sleep 4 & echo started").text, "started");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_cancelled_job_never_starts() {
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(execute(Command::new("true"), &cancel, TIME_LIMIT).is_err());
    }
}
