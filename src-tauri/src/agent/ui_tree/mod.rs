//! The elements of the window in front, read from the system's accessibility service.
//!
//! Elements are pressed through that service as well, never by coordinates: on Wayland an app
//! doesn't know where on the screen it is.

#[cfg(target_os = "linux")]
mod linux;

use super::protocol::Button;
use serde_json::{json, Value};

/// Longest name or value the phone gets.
const MAX_TEXT: usize = 120;

#[derive(Debug, Clone, Default)]
pub struct Window {
    pub app: String,
    pub title: String,
    pub elements: Vec<Element>,
}

#[derive(Debug, Clone, Default)]
pub struct Element {
    pub id: u64,
    pub role: &'static str,
    /// Uncut, so that nothing risky can hide behind a long name.
    pub full_name: String,
    pub value: String,
    pub focused: bool,
    pub enabled: bool,
    #[cfg(target_os = "linux")]
    handle: linux::Handle,
}

impl Element {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "role": self.role,
            "name": shorten(&self.full_name),
            "value": shorten(&self.value),
            "focused": self.focused,
            "enabled": self.enabled,
        })
    }

    /// For the user: the name, or what kind of thing it is.
    pub fn label(&self) -> String {
        if self.full_name.is_empty() {
            format!("the {}", self.role)
        } else {
            format!("“{}”", shorten(&self.full_name))
        }
    }
}

fn shorten(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT {
        return text.to_string();
    }
    text.chars().take(MAX_TEXT - 1).chain(['…']).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenWindow {
    pub app: String,
    pub title: String,
    pub active: bool,
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    /// The element is gone or has become something else.
    Stale,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Other(String),
}

pub trait UiTree: Send + Sync {
    fn available(&self) -> bool;
    /// The window in front. Without elements when the app doesn't describe itself.
    fn read(&self) -> Window;
    fn windows(&self) -> Vec<OpenWindow>;
    fn press(&self, element: &Element, button: Button, count: u32) -> Result<(), Failure>;
    /// Focuses the element and puts the text into it. False when it only has the focus and the
    /// text still has to be typed.
    fn enter_text(&self, element: &Element, text: &str) -> Result<bool, Failure>;
}

/// Opened once per agent connection; dropping it gives the accessibility setting back.
pub fn open() -> Box<dyn UiTree> {
    #[cfg(target_os = "linux")]
    return Box::new(linux::AtSpi::open());
    #[cfg(not(target_os = "linux"))]
    Box::new(NoTree)
}

/// Undoes a setting that an earlier run of this app could not give back.
pub fn recover() {
    #[cfg(target_os = "linux")]
    linux::recover();
}

/// Systems whose elements can't be read yet.
#[cfg(not(target_os = "linux"))]
pub struct NoTree;

#[cfg(not(target_os = "linux"))]
impl UiTree for NoTree {
    fn available(&self) -> bool {
        false
    }
    fn read(&self) -> Window {
        Window::default()
    }
    fn windows(&self) -> Vec<OpenWindow> {
        Vec::new()
    }
    fn press(&self, _: &Element, _: Button, _: u32) -> Result<(), Failure> {
        Err(Failure::Stale)
    }
    fn enter_text(&self, _: &Element, _: &str) -> Result<bool, Failure> {
        Err(Failure::Stale)
    }
}
