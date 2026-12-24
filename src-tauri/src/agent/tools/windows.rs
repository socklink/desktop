//! Which windows are open.

use crate::agent::protocol::Outcome;
use crate::agent::ui_tree::{OpenWindow, UiTree};
use serde_json::json;
use std::process::Command;

pub fn list(ui: &dyn UiTree) -> Outcome {
    let mut open = ui.windows();
    // On Wayland this only knows the older X11 programs, so it adds to the list.
    let named = named_windows();
    if open.is_empty() {
        if let Err(e) = &named {
            return Outcome::failed(e);
        }
    }
    for title in named.unwrap_or_default() {
        if !open.iter().any(|w| w.title == title || w.app == title) {
            open.push(OpenWindow { app: String::new(), title, active: false });
        }
    }
    let line = |w: &OpenWindow| {
        let name = if w.app.is_empty() || w.title.contains(&w.app) { w.title.clone() } else { format!("{} ({})", w.title, w.app) };
        if w.active { format!("{name} – in front") } else { name }
    };
    let text = if open.is_empty() {
        "No open windows found".to_string()
    } else {
        open.iter().map(line).collect::<Vec<_>>().join("\n")
    };
    let data = open.iter().map(|w| json!({ "app": w.app, "title": w.title, "active": w.active })).collect::<Vec<_>>();
    Outcome::ok(text).with(json!({ "windows": data }))
}

/// Window titles, or program names where there is nothing better.
fn named_windows() -> Result<Vec<String>, String> {
    let text = raw_list()?;
    let titles: Vec<String> = if cfg!(target_os = "linux") {
        // "0x04000007  0 host Title with spaces"
        text.lines()
            .filter_map(|l| {
                let mut rest = l;
                for _ in 0..3 {
                    rest = rest.trim_start().split_once(char::is_whitespace)?.1;
                }
                Some(rest.trim().to_string())
            })
            .collect()
    } else if cfg!(target_os = "macos") {
        text.split(',').map(|s| s.trim().to_string()).collect()
    } else {
        let script = "Get-Process | Where-Object MainWindowTitle | ForEach-Object MainWindowTitle";
        let out = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).output();
        let out = out.map_err(|_| "Failed to get window list".to_string())?;
        String::from_utf8_lossy(&out.stdout).lines().map(|s| s.trim().to_string()).collect()
    };
    Ok(titles.into_iter().filter(|t| !t.is_empty()).collect())
}

/// The system's own list as it is, which older phones show.
pub fn raw_list() -> Result<String, String> {
    #[cfg(target_os = "linux")]
    let out = Command::new("wmctrl").arg("-l").output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "'wmctrl' is not installed. Please install it on the desktop: sudo apt install wmctrl".to_string()
        } else {
            format!("Failed to get window list: {e}")
        }
    });
    #[cfg(target_os = "macos")]
    let out = Command::new("osascript")
        .arg("-e")
        .arg("tell application \"System Events\" to get name of every application process whose visible is true")
        .output()
        .map_err(|_| "Failed to get window list".to_string());
    #[cfg(target_os = "windows")]
    let out = Command::new("tasklist").output().map_err(|_| "Failed to get window list".to_string());
    Ok(String::from_utf8_lossy(&out?.stdout).to_string())
}
