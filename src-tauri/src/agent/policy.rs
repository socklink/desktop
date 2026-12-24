//! What runs directly, what the user has to approve, and what never runs. Pure code: it only
//! looks at the call and at what the connection did before, except that for `open` it has to
//! know what is there.

use super::protocol::Call;
use super::tools::files;

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Allow,
    /// `detail` is exactly what will happen: the full command or text.
    Ask { title: String, detail: String },
    Refuse(String),
}

#[derive(Default)]
pub struct Context<'a> {
    /// Text typed on this connection that has not been submitted yet.
    pub typed: &'a str,
    /// Full name of the element the call is about.
    pub element: Option<&'a str>,
}

/// Typed text remembered for the approval of a later Enter.
const MAX_TYPED: usize = 16 * 1024;

/// What was typed but not submitted yet.
#[derive(Default)]
pub struct Typed(String);

impl Typed {
    /// To be called before a call runs. Returns what was waiting until then.
    pub fn start(&mut self, call: &Call) -> String {
        let before = self.0.clone();
        if let Call::TypeText { text, .. } = call {
            // Noted first: even a cancelled call may have typed some of it.
            self.0.push_str(text);
            self.0 = last_part(&self.0, MAX_TYPED).to_string();
        }
        before
    }

    pub fn finish(&mut self, call: &Call, done: bool) {
        match call {
            Call::PressKey { key } if done && submits(key) => self.0.clear(),
            Call::TypeText { text, .. } if done => {
                // Whatever follows the last line break is still waiting.
                if let Some(end) = text.rfind(['\n', '\r']) {
                    self.0 = text[end + 1..].to_string();
                }
            }
            _ => {}
        }
    }
}

fn last_part(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Commands that only read, matched as a whole and started without a shell.
const READ_ONLY: &[&[&str]] = &[
    &["df"],
    &["df", "-h"],
    &["free"],
    &["free", "-h"],
    &["free", "-m"],
    &["uptime"],
    &["date"],
    &["uname"],
    &["uname", "-a"],
    &["uname", "-r"],
    &["whoami"],
    &["id"],
    &["hostname"],
    &["lscpu"],
    &["lsblk"],
    &["nproc"],
];

pub fn decide(call: &Call, context: &Context) -> Decision {
    match call {
        Call::Lookup(_)
        | Call::Observe { .. }
        | Call::Windows
        | Call::OpenApp { .. }
        | Call::FindFiles { .. }
        | Call::Volume(_)
        | Call::Media(_)
        | Call::Scroll { .. }
        | Call::Drag { .. } => Decision::Allow,

        // Antigravity asks by itself before each command and change, in the middle of the call.
        Call::Antigravity { .. } | Call::AntigravityPrepare | Call::AntigravityStatus | Call::AntigravitySignIn => Decision::Allow,

        Call::Open { target } => match files::question(target) {
            Ok(None) => Decision::Allow,
            Ok(Some((title, detail))) => ask(title, &detail),
            Err(why) => Decision::Refuse(why),
        },

        Call::RunCommand { command } => {
            if command.trim().is_empty() || command.contains('\0') {
                Decision::Refuse("That is not a command".to_string())
            } else if read_only(command).is_some() {
                Decision::Allow
            } else {
                ask("Run a command", command)
            }
        }

        Call::TypeText { text, .. } => {
            // Escape, ctrl+c and the like would act as keys, not as text.
            if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
                Decision::Refuse("The text holds control characters".to_string())
            } else if text.contains(['\n', '\r']) {
                ask("Type and submit text", text)
            } else {
                Decision::Allow
            }
        }

        // Typing into a terminal and pressing Enter runs a command by another route.
        Call::PressKey { key } => {
            if submits(key) && !context.typed.trim().is_empty() {
                ask("Submit the typed text", context.typed)
            } else {
                Decision::Allow
            }
        }

        Call::Click { .. } => match context.element {
            Some(name) if is_risky(name) => ask("Press a button", name),
            _ => Decision::Allow,
        },
    }
}

fn ask(title: &str, detail: &str) -> Decision {
    Decision::Ask { title: title.to_string(), detail: detail.to_string() }
}

/// The argument list when `command` is exactly one of the read-only commands.
pub fn read_only(command: &str) -> Option<&'static [&'static str]> {
    READ_ONLY.iter().copied().find(|argv| argv.join(" ") == command.trim_matches(' '))
}

/// Whether a key sends what was typed. Unknown spellings of Enter count too, such as
/// `KP_Enter`, a hexadecimal keysym or a raw keycode.
pub fn submits(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let mut parts: Vec<&str> = key.split('+').map(str::trim).collect();
    let last = parts.pop().unwrap_or("");
    let is_enter = last.contains("enter") || last.contains("return") || last.contains("linefeed");
    let is_code = last.starts_with("0x") || (last.len() > 1 && last.bytes().all(|b| b.is_ascii_digit()));
    let ctrl = parts.iter().any(|p| p.starts_with("ctrl") || p.starts_with("control"));
    is_enter || is_code || (ctrl && matches!(last, "j" | "m" | "o"))
}

/// Words that name something hard to undo, compared with whole words.
const RISKY: &[&str] = &[
    "delete", "deletes", "remove", "removes", "erase", "wipe", "discard", "destroy", "purge",
    "send", "submit", "publish", "post", "tweet", "reply",
    "pay", "buy", "purchase", "checkout", "donate", "subscribe", "bid",
    "uninstall", "reset", "overwrite", "replace",
    "shutdown", "poweroff", "restart", "reboot", "hibernate",
    "logout", "logoff", "signout", "deactivate", "revoke", "unpair", "terminate", "kill",
];

/// The same for words that are only risky together.
const RISKY_PHRASES: &[&[&str]] = &[
    &["shut", "down"],
    &["power", "off"],
    &["turn", "off"],
    &["log", "out"],
    &["log", "off"],
    &["sign", "out"],
    &["force", "quit"],
    &["force", "stop"],
    &["end", "task"],
    &["empty", "trash"],
    &["empty", "bin"],
    &["to", "trash"],
    &["to", "bin"],
    &["place", "order"],
    &["order", "now"],
    &["check", "out"],
    &["transfer", "money"],
    &["send", "money"],
    &["clear", "data"],
    &["clear", "history"],
    &["clear", "all"],
    &["close", "account"],
    &["format", "disk"],
    &["format", "drive"],
    &["format", "partition"],
    &["format", "volume"],
];

pub fn is_risky(name: &str) -> bool {
    let words = words(name);
    words.iter().any(|w| RISKY.contains(&w.as_str()))
        || RISKY_PHRASES.iter().any(|phrase| {
            // In order, with at most two words in between: "Empty the trash", "Log Adhil out".
            let mut from = 0;
            phrase.iter().enumerate().all(|(i, part)| {
                let window = if i == 0 { words.len() } else { (from + 3).min(words.len()) };
                match words[from.min(window)..window].iter().position(|w| w == part) {
                    Some(at) => {
                        from += at + 1;
                        true
                    }
                    None => false,
                }
            })
        })
}

/// Lower-case words. "btnDelete" is two, and invisible characters can't split or hide one.
fn words(name: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![String::new()];
    let mut was_lower = false;
    for c in name.chars() {
        let invisible = matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}');
        if invisible {
            continue;
        }
        if !c.is_alphanumeric() || (c.is_uppercase() && was_lower) {
            out.push(String::new());
        }
        if c.is_alphanumeric() {
            out.last_mut().expect("never empty").extend(c.to_lowercase());
        }
        was_lower = c.is_lowercase();
    }
    out.retain(|w| !w.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::super::protocol::{Button, ElementRef, Target, Topic};
    use super::*;

    fn command(command: &str) -> Decision {
        decide(&Call::RunCommand { command: command.to_string() }, &Context::default())
    }

    fn asks(decision: Decision) -> bool {
        matches!(decision, Decision::Ask { .. })
    }

    fn key(key: &str, typed: &str) -> Decision {
        decide(&Call::PressKey { key: key.to_string() }, &Context { typed, element: None })
    }

    fn text(text: &str) -> Decision {
        decide(&Call::TypeText { text: text.to_string(), element: None }, &Context::default())
    }

    fn click(name: Option<&str>) -> Decision {
        let target = Target::Element(ElementRef { snapshot: 1, element: 1 });
        decide(&Call::Click { target, button: Button::Left, count: 1 }, &Context { typed: "", element: name })
    }

    #[test]
    fn looking_and_opening_run_directly() {
        for call in [
            Call::Lookup(Topic::Disk),
            Call::Windows,
            Call::Observe { image: true, max_width: None },
            Call::OpenApp { name: "Files".to_string() },
            Call::Scroll { up: true, amount: 3 },
        ] {
            assert_eq!(decide(&call, &Context { typed: "rm -rf ~", element: None }), Decision::Allow, "{call:?}");
        }
    }

    #[test]
    fn only_exact_read_only_commands_run_directly() {
        for c in ["df -h", "free -h", "uptime", "date", "uname -a", "whoami", "hostname", " df -h "] {
            assert_eq!(command(c), Decision::Allow, "{c}");
        }
        for c in [
            "ls", "rm -rf ~", "date -s 2020-01-01", "hostname evil", "sudo whoami", "DF -H", "df  -h",
            "/tmp/df -h", "./uptime",
        ] {
            assert!(asks(command(c)), "{c}");
        }
    }

    #[test]
    fn shell_tricks_always_ask() {
        for c in [
            "date; rm -rf ~", "date;", "uptime | sh", "whoami && reboot", "whoami || reboot", "date &", "date $(reboot)",
            "date `reboot`", "date > ~/.bashrc", "date < /etc/passwd", "'date'", "\"date\"", "da\\te", "date\nreboot",
            "date\n", "\ndate", "date\r", "date\t", "$(date)", "date #", "date\u{a0}", "{date,}", "~/date", "date *",
        ] {
            assert!(asks(command(c)), "{c:?}");
            assert_eq!(read_only(c), None, "{c:?}");
        }
    }

    #[test]
    fn the_user_sees_the_exact_command() {
        let c = "echo 'hi'  ;\n rm x";
        assert_eq!(command(c), Decision::Ask { title: "Run a command".to_string(), detail: c.to_string() });
    }

    #[test]
    fn no_command_is_refused() {
        assert!(matches!(command("  \n"), Decision::Refuse(_)));
        assert!(matches!(command("date\0"), Decision::Refuse(_)));
    }

    #[test]
    fn typing_asks_only_when_it_submits() {
        assert_eq!(text("hello; $(world)"), Decision::Allow);
        assert_eq!(text("a\tb"), Decision::Allow);
        assert!(asks(text("ls\n")));
        assert!(asks(text("a\rb")));
        assert!(matches!(text("\u{3}"), Decision::Refuse(_)));
        assert!(matches!(text("\u{1b}[A"), Decision::Refuse(_)));
    }

    #[test]
    fn submitting_typed_text_asks() {
        for k in [
            "Enter", "Return", "return", "KP_Enter", "ISO_Enter", "Linefeed", "ctrl+Enter", "shift+Return", "ctrl+j", "ctrl+m",
            "Ctrl+M", "ctrl+o", "ctrl+shift+m", "Control_L+m", "0xff0d", "36",
        ] {
            assert_eq!(key(k, "rm -rf ~"), ask("Submit the typed text", "rm -rf ~"), "{k}");
            assert_eq!(key(k, ""), Decision::Allow, "{k} with nothing typed");
        }
        for k in ["Escape", "Tab", "ctrl+l", "m", "o", "alt+F4", "5"] {
            assert_eq!(key(k, "rm -rf ~"), Decision::Allow, "{k}");
        }
    }

    #[test]
    fn risky_buttons_ask() {
        for name in [
            "Delete", "Delete file", "DELETE", "Move to Trash", "Empty the Trash…", "Remove from list", "Send", "Send now (Ctrl+Enter)",
            "Pay ₹500", "Buy now", "Uninstall", "Shut Down…", "Power Off", "Restart", "Log Out", "Log Adhil out", "Sign out",
            "btnDelete", "De\u{200b}lete", "\u{202e}Delete", "Place your order", "permanently-delete", "Format the disk",
        ] {
            assert_eq!(click(Some(name)), ask("Press a button", name), "{name}");
        }
        for name in [
            "Save", "Trash", "Sort order", "Back", "Sent", "Postpone", "Undelete-able", "Payment methods", "Turn on", "Off", "",
            "Down", "Shut the front door and slow down", "Senders", "New Folder", "Forward", "Format",
        ] {
            assert_eq!(click(Some(name)), Decision::Allow, "{name}");
        }
        assert_eq!(click(None), Decision::Allow);
    }
}
