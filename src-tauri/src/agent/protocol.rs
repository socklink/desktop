//! Messages between phone and computer: one JSON object per line, UTF-8.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const PROTOCOL: u32 = 1;

/// Longest text one `type_text` may hold.
const MAX_TEXT: usize = 8192;
const MAX_COMMAND: usize = 8192;
const MAX_PROMPT: usize = 8192;
const MAX_SCROLL: i64 = 100;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromPhone {
    Call {
        id: u64,
        #[serde(default)]
        tool: String,
        #[serde(default)]
        args: Value,
    },
    Approve {
        id: u64,
        approval: String,
        allow: bool,
    },
    Cancel {
        id: u64,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToPhone<'a> {
    Hello { protocol: u32, os: &'a str, tools: Vec<&'static str>, ui_tree: bool },
    NeedsApproval { id: u64, approval: &'a str, title: &'a str, detail: &'a str },
    Progress {
        id: u64,
        text: &'a str,
        /// A step of Antigravity's: `key`, `title`, `detail` and `state`.
        #[serde(skip_serializing_if = "Option::is_none")]
        step: Option<&'a Value>,
    },
    Result { id: u64, ok: bool, text: &'a str, data: &'a Value },
}

/// How a call ended.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub ok: bool,
    pub text: String,
    pub data: Value,
}

impl Outcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { ok: true, text: text.into(), data: json!({}) }
    }

    pub fn failed(text: impl Into<String>) -> Self {
        Self { ok: false, text: text.into(), data: json!({}) }
    }

    pub fn refused(text: impl Into<String>) -> Self {
        Self::failed(text).with(json!({ "reason": "refused" }))
    }

    pub fn cancelled() -> Self {
        Self::failed("Cancelled").with(json!({ "reason": "cancelled" }))
    }

    pub fn stale() -> Self {
        Self::failed("That is no longer on the screen").with(json!({ "reason": "stale" }))
    }

    pub fn with(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
}

impl From<Result<String, String>> for Outcome {
    fn from(result: Result<String, String>) -> Self {
        result.map_or_else(Outcome::failed, Outcome::ok)
    }
}

/// An element of one `observe`. Numbers mean nothing without the snapshot they came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ElementRef {
    pub snapshot: u64,
    pub element: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    Element(ElementRef),
    Point(i32, i32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Button {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Topic {
    Disk,
    Memory,
    Battery,
    Date,
    Uptime,
    Network,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Volume {
    Read,
    /// In percent.
    Set(u8),
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Media {
    PlayPause,
    Next,
    Previous,
}

/// A tool with checked arguments.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    OpenApp { name: String },
    /// A file, a folder or a web address.
    Open { target: String },
    FindFiles { name: String, folder: Option<String> },
    Volume(Volume),
    Media(Media),
    Lookup(Topic),
    RunCommand { command: String },
    Windows,
    Observe { image: bool, max_width: Option<u32> },
    Click { target: Target, button: Button, count: u32 },
    TypeText { text: String, element: Option<ElementRef> },
    PressKey { key: String },
    Scroll { up: bool, amount: i32 },
    Drag { from: (i32, i32), to: (i32, i32) },
    /// A whole request for the Antigravity CLI on this computer.
    Antigravity { prompt: String },
    /// Starts it, so that the first request doesn't have to wait.
    AntigravityPrepare,
    AntigravityStatus,
    AntigravitySignIn,
}

impl Call {
    pub fn parse(tool: &str, args: &Value) -> Result<Self, String> {
        let empty = Map::new();
        let args = Args(args.as_object().unwrap_or(&empty));
        Ok(match tool {
            "open_app" => Call::OpenApp { name: args.text("name")?.trim().to_string() },
            "open" => Call::Open { target: args.text("target")?.trim().to_string() },
            "find_files" => Call::FindFiles {
                name: Some(args.text("name")?.trim()).filter(|n| !n.is_empty()).ok_or("name is missing")?.to_string(),
                folder: args.text("folder").ok().map(|f| f.trim().to_string()),
            },
            "volume" => Call::Volume(match (args.number("level")?, args.text("change").ok()) {
                (Some(level), _) => Volume::Set(level.clamp(0, 100) as u8),
                (None, Some("up")) => Volume::Up,
                (None, Some("down")) => Volume::Down,
                (None, Some(other)) => return Err(format!("unknown change '{other}'")),
                (None, None) => Volume::Read,
            }),
            "media" => Call::Media(match args.text("action")? {
                "play_pause" => Media::PlayPause,
                "next" => Media::Next,
                "previous" => Media::Previous,
                other => return Err(format!("unknown action '{other}'")),
            }),
            "lookup" => Call::Lookup(match args.text("topic")? {
                "disk" => Topic::Disk,
                "memory" => Topic::Memory,
                "battery" => Topic::Battery,
                "date" => Topic::Date,
                "uptime" => Topic::Uptime,
                "network" => Topic::Network,
                other => return Err(format!("unknown topic '{other}'")),
            }),
            "run_command" => {
                let command = args.text("command")?;
                if command.len() > MAX_COMMAND {
                    return Err("the command is too long".to_string());
                }
                Call::RunCommand { command: command.to_string() }
            }
            "windows" => Call::Windows,
            "observe" => Call::Observe {
                image: args.flag("image"),
                max_width: args.number("max_width")?.map(|n| n.clamp(1, 16_384) as u32),
            },
            "click" => Call::Click {
                target: match (args.element()?, args.point("x", "y")?) {
                    (Some(element), _) => Target::Element(element),
                    (None, Some((x, y))) => Target::Point(x, y),
                    (None, None) => return Err("click needs snapshot and element, or x and y".to_string()),
                },
                button: match args.0.get("button").and_then(Value::as_str) {
                    None | Some("left") => Button::Left,
                    Some("right") => Button::Right,
                    Some(other) => return Err(format!("unknown button '{other}'")),
                },
                count: match args.number("count")? {
                    None | Some(1) => 1,
                    Some(2) => 2,
                    Some(_) => return Err("count must be 1 or 2".to_string()),
                },
            },
            "type_text" => {
                let text = args.text("text")?;
                if text.len() > MAX_TEXT {
                    return Err("the text is too long".to_string());
                }
                Call::TypeText { text: text.to_string(), element: args.element()? }
            }
            "press_key" => Call::PressKey { key: args.text("key")?.trim().to_string() },
            "scroll" => Call::Scroll {
                up: match args.text("direction")? {
                    "up" => true,
                    "down" => false,
                    other => return Err(format!("unknown direction '{other}'")),
                },
                amount: args.number("amount")?.unwrap_or(3).clamp(1, MAX_SCROLL) as i32,
            },
            "drag" => Call::Drag {
                from: args.point("from_x", "from_y")?.ok_or("drag needs from_x and from_y")?,
                to: args.point("to_x", "to_y")?.ok_or("drag needs to_x and to_y")?,
            },
            "antigravity" => {
                let prompt = args.text("prompt")?.trim();
                if prompt.is_empty() {
                    return Err("prompt is missing".to_string());
                }
                if prompt.len() > MAX_PROMPT {
                    return Err("the request is too long".to_string());
                }
                Call::Antigravity { prompt: prompt.to_string() }
            }
            "antigravity_prepare" => Call::AntigravityPrepare,
            "antigravity_status" => Call::AntigravityStatus,
            "antigravity_sign_in" => Call::AntigravitySignIn,
            other => return Err(format!("unknown tool '{other}'")),
        })
    }

    pub fn tool(&self) -> &'static str {
        match self {
            Call::OpenApp { .. } => "open_app",
            Call::Open { .. } => "open",
            Call::FindFiles { .. } => "find_files",
            Call::Volume(_) => "volume",
            Call::Media(_) => "media",
            Call::Lookup(_) => "lookup",
            Call::RunCommand { .. } => "run_command",
            Call::Windows => "windows",
            Call::Observe { .. } => "observe",
            Call::Click { .. } => "click",
            Call::TypeText { .. } => "type_text",
            Call::PressKey { .. } => "press_key",
            Call::Scroll { .. } => "scroll",
            Call::Drag { .. } => "drag",
            Call::Antigravity { .. } => "antigravity",
            Call::AntigravityPrepare => "antigravity_prepare",
            Call::AntigravityStatus => "antigravity_status",
            Call::AntigravitySignIn => "antigravity_sign_in",
        }
    }

    /// Looks at or acts on the screen. These run one after another, in the order they arrived.
    pub fn uses_screen(&self) -> bool {
        matches!(
            self,
            Call::Observe { .. }
                | Call::Click { .. }
                | Call::TypeText { .. }
                | Call::PressKey { .. }
                | Call::Scroll { .. }
                | Call::Drag { .. }
        )
    }

    pub fn element(&self) -> Option<ElementRef> {
        match self {
            Call::Click { target: Target::Element(element), .. } => Some(*element),
            Call::TypeText { element, .. } => *element,
            _ => None,
        }
    }
}

struct Args<'a>(&'a Map<String, Value>);

impl<'a> Args<'a> {
    fn text(&self, name: &str) -> Result<&'a str, String> {
        self.0
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{name} is missing"))
    }

    fn flag(&self, name: &str) -> bool {
        self.0.get(name).and_then(Value::as_bool).unwrap_or(false)
    }

    /// Whole numbers, also when written as `12.0` or `"12"`, as models do.
    fn number(&self, name: &str) -> Result<Option<i64>, String> {
        let n = match self.0.get(name) {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
            Some(_) => None,
        };
        n.filter(|n| n.is_finite() && n.abs() < 1e15)
            .map(|n| Some(n.round() as i64))
            .ok_or_else(|| format!("{name} must be a number"))
    }

    fn point(&self, x: &str, y: &str) -> Result<Option<(i32, i32)>, String> {
        let pixel = |n: i64| n.clamp(0, 100_000) as i32;
        match (self.number(x)?, self.number(y)?) {
            (Some(x), Some(y)) => Ok(Some((pixel(x), pixel(y)))),
            (None, None) => Ok(None),
            _ => Err(format!("{x} and {y} belong together")),
        }
    }

    fn element(&self) -> Result<Option<ElementRef>, String> {
        let whole = |n: i64| u64::try_from(n).map_err(|_| "element numbers can't be negative".to_string());
        match (self.number("snapshot")?, self.number("element")?) {
            (Some(s), Some(e)) => Ok(Some(ElementRef { snapshot: whole(s)?, element: whole(e)? })),
            (_, None) => Ok(None),
            (None, Some(_)) => Err("element needs the snapshot it came from".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(tool: &str, args: Value) -> Result<Call, String> {
        Call::parse(tool, &args)
    }

    #[test]
    fn messages_have_the_agreed_shape() {
        let line = |m: ToPhone| serde_json::to_value(m).unwrap();
        assert_eq!(
            line(ToPhone::Hello { protocol: 1, os: "linux", tools: vec!["open_app"], ui_tree: true }),
            json!({"type":"hello","protocol":1,"os":"linux","tools":["open_app"],"ui_tree":true})
        );
        assert_eq!(
            line(ToPhone::NeedsApproval { id: 7, approval: "n", title: "Run a command", detail: "ls" }),
            json!({"type":"needs_approval","id":7,"approval":"n","title":"Run a command","detail":"ls"})
        );
        assert_eq!(line(ToPhone::Progress { id: 7, text: "t", step: None }), json!({"type":"progress","id":7,"text":"t"}));
        assert_eq!(
            line(ToPhone::Progress { id: 7, text: "t", step: Some(&json!({"key":"a"})) }),
            json!({"type":"progress","id":7,"text":"t","step":{"key":"a"}})
        );
        assert_eq!(
            line(ToPhone::Result { id: 7, ok: true, text: "t", data: &json!({"exit_code":0}) }),
            json!({"type":"result","id":7,"ok":true,"text":"t","data":{"exit_code":0}})
        );
    }

    #[test]
    fn reads_every_phone_message() {
        let read = |s: &str| serde_json::from_str::<FromPhone>(s);
        assert!(matches!(read(r#"{"type":"call","id":7,"tool":"windows","args":{}}"#), Ok(FromPhone::Call { id: 7, .. })));
        assert!(matches!(read(r#"{"type":"call","id":7,"tool":"windows"}"#), Ok(FromPhone::Call { .. })));
        assert!(matches!(
            read(r#"{"type":"approve","id":7,"approval":"x","allow":true}"#),
            Ok(FromPhone::Approve { id: 7, allow: true, .. })
        ));
        assert!(matches!(read(r#"{"type":"cancel","id":7}"#), Ok(FromPhone::Cancel { id: 7 })));
        assert!(read(r#"{"type":"command","command":"ls"}"#).is_err());
    }

    #[test]
    fn clicks_take_an_element_or_a_point() {
        let element = ElementRef { snapshot: 3, element: 12 };
        assert_eq!(
            parse("click", json!({"snapshot":3,"element":12})),
            Ok(Call::Click { target: Target::Element(element), button: Button::Left, count: 1 })
        );
        assert_eq!(
            parse("click", json!({"x":10.4,"y":"20","button":"right","count":2})),
            Ok(Call::Click { target: Target::Point(10, 20), button: Button::Right, count: 2 })
        );
        assert!(parse("click", json!({})).is_err());
        assert!(parse("click", json!({"element":12})).is_err(), "an element needs its snapshot");
        assert!(parse("click", json!({"x":1})).is_err());
        assert!(parse("click", json!({"x":1,"y":1,"count":3})).is_err());
    }

    #[test]
    fn bad_arguments_are_named() {
        assert_eq!(parse("open_app", json!({})), Err("name is missing".to_string()));
        assert!(parse("lookup", json!({"topic":"passwords"})).is_err());
        assert!(parse("scroll", json!({"direction":"sideways"})).is_err());
        assert!(parse("nonsense", json!({})).is_err());
        assert_eq!(parse("scroll", json!({"direction":"up","amount":9999})), Ok(Call::Scroll { up: true, amount: 100 }));
    }
}
