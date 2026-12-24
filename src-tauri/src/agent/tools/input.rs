//! Mouse and keyboard, for the agent and for the terminal's older `action` messages.
//!
//! Linux goes through the desktop portal on Wayland and xdotool on X11.

use crate::agent::protocol::Button;

#[cfg(target_os = "linux")]
use crate::system::wayland_desktop::{self as wayland, Request};

/// Typing stops within about half a second of a cancel.
#[cfg(target_os = "linux")]
const TYPED_AT_ONCE: usize = 40;

#[cfg(target_os = "linux")]
fn portal(request: Request) -> Result<(), String> {
    wayland::run(request).map(|_| ())
}

#[cfg(target_os = "linux")]
fn xdotool(args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new("xdotool").args(args).output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "'xdotool' is not installed. Please install it on the desktop: sudo apt install xdotool".to_string()
        } else {
            format!("xdotool failed: {e}")
        }
    })?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("xdotool failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// The X11 names of keys that are usually written differently.
#[cfg(target_os = "linux")]
fn xdotool_key(key: &str) -> String {
    let name = |part: &str| {
        let known = match part.to_ascii_lowercase().as_str() {
            "enter" | "return" => "Return",
            "escape" | "esc" => "Escape",
            "tab" => "Tab",
            "backspace" => "BackSpace",
            "delete" | "del" => "Delete",
            "insert" => "Insert",
            "home" => "Home",
            "end" => "End",
            "up" | "arrowup" => "Up",
            "down" | "arrowdown" => "Down",
            "left" | "arrowleft" => "Left",
            "right" | "arrowright" => "Right",
            "pageup" | "page_up" | "pgup" => "Prior",
            "pagedown" | "page_down" | "pgdn" => "Next",
            "space" => "space",
            "menu" => "Menu",
            "control" => "ctrl",
            "option" => "alt",
            "meta" | "win" | "cmd" => "super",
            _ => return part.to_string(),
        };
        known.to_string()
    };
    key.split('+').map(name).collect::<Vec<_>>().join("+")
}

#[cfg(target_os = "macos")]
fn system_events(command: &str, env: Option<(&str, &str)>) {
    let mut c = std::process::Command::new("osascript");
    if let Some((name, value)) = env {
        c.env(name, value);
    }
    let _ = c.arg("-e").arg(format!("tell application \"System Events\" to {command}")).output();
}

#[cfg(target_os = "windows")]
fn powershell(script: &str, env: &[(&str, &str)]) {
    let _ = std::process::Command::new("powershell")
        .envs(env.iter().copied())
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output();
}

pub fn click(x: i32, y: i32, button: Button, count: u32) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if wayland::is_wayland() {
            let button = match button {
                Button::Left => wayland::BTN_LEFT,
                Button::Right => wayland::BTN_RIGHT,
            };
            return portal(Request::Click { x, y, button, count });
        }
        let button = if button == Button::Left { "1" } else { "3" };
        xdotool(&[
            "mousemove", "--", &x.to_string(), &y.to_string(),
            "click", "--repeat", &count.to_string(), "--delay", "100", button,
        ])
    }
    #[cfg(target_os = "macos")]
    {
        let _ = count;
        let how = if button == Button::Right { " using control down" } else { "" };
        system_events(&format!("click at {{{x}, {y}}}{how}"), None);
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        // Only the pointer moves so far. The agent doesn't offer clicking on Windows.
        if button == Button::Left && count == 1 {
            powershell(
                "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point([int]$env:SOCKLINK_X, [int]$env:SOCKLINK_Y)",
                &[("SOCKLINK_X", &x.to_string()), ("SOCKLINK_Y", &y.to_string())],
            );
        }
        Ok(())
    }
}

pub fn drag(from: (i32, i32), to: (i32, i32)) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if wayland::is_wayland() {
            return portal(Request::Drag { from, to });
        }
        xdotool(&[
            "mousemove", "--", &from.0.to_string(), &from.1.to_string(), "mousedown", "1",
            "mousemove", "--", &to.0.to_string(), &to.1.to_string(), "mouseup", "1",
        ])
    }
    // Not possible yet. The agent doesn't offer it there.
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (from, to);
        Ok(())
    }
}

/// Types on the keyboard into whatever has the focus.
pub fn type_text(text: &str, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let characters: Vec<char> = text.chars().collect();
        for part in characters.chunks(TYPED_AT_ONCE) {
            if cancelled() {
                return Err("Cancelled".to_string());
            }
            let part: String = part.iter().collect();
            if wayland::is_wayland() {
                portal(Request::Type(part))?;
            } else {
                xdotool(&["type", "--clearmodifiers", "--", &part])?;
            }
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = cancelled;
        system_events("keystroke (system attribute \"SOCKLINK_TEXT\")", Some(("SOCKLINK_TEXT", text)));
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let _ = cancelled;
        powershell(
            "Add-Type -AssemblyName System.Windows.Forms; $escaped = [regex]::Replace($env:SOCKLINK_TEXT, '([+^%~()\\[\\]{}])', '{$1}'); [System.Windows.Forms.SendKeys]::SendWait($escaped)",
            &[("SOCKLINK_TEXT", text)],
        );
        Ok(())
    }
}

pub fn press_key(key: &str) -> Result<(), String> {
    if !is_safe_keysym(key) {
        return Err(format!("'{key}' is not a key"));
    }
    #[cfg(target_os = "linux")]
    {
        if wayland::is_wayland() {
            return portal(Request::Key(key.to_string()));
        }
        xdotool(&["key", "--clearmodifiers", "--", &xdotool_key(key)])
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(code) = macos_virtual_keycode(key) {
            system_events(&format!("key code {code}"), None);
        } else if key.len() == 1 && key.chars().all(|c| c.is_ascii_alphanumeric()) {
            system_events("keystroke (system attribute \"SOCKLINK_KEY\")", Some(("SOCKLINK_KEY", key)));
        } else {
            return Err("Unsupported key name on macOS".to_string());
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let token = windows_sendkeys_token(key).ok_or("Unsupported key name on Windows")?;
        powershell(
            "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait($env:SOCKLINK_KEY)",
            &[("SOCKLINK_KEY", &token)],
        );
        Ok(())
    }
}

pub fn scroll(up: bool, amount: i32) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if wayland::is_wayland() {
            return portal(Request::Scroll(if up { -amount } else { amount }));
        }
        xdotool(&["click", "--repeat", &amount.to_string(), if up { "4" } else { "5" }])
    }
    #[cfg(target_os = "macos")]
    {
        system_events(&format!("scroll down by {}", if up { amount } else { -amount }), None);
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (up, amount);
        Ok(())
    }
}

/// Validates key chord specifications (e.g. `Return`, `ctrl+c`, `alt+F4`, `BackSpace`)
/// so arbitrary flags or script fragments are never forwarded to input helpers.
pub fn is_safe_keysym(k: &str) -> bool {
    if k.is_empty() || k.len() > 64 || k.starts_with('-') {
        return false;
    }
    k.split('+').all(|part| {
        !part.is_empty()
            && part.len() <= 24
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

#[cfg(any(target_os = "windows", test))]
fn windows_sendkeys_token(k: &str) -> Option<String> {
    let mapped = match k {
        "Enter" | "Return" => "{ENTER}".to_string(),
        "Escape" | "Esc" => "{ESC}".to_string(),
        "Tab" => "{TAB}".to_string(),
        "Delete" | "Del" => "{DELETE}".to_string(),
        "Backspace" | "BackSpace" => "{BACKSPACE}".to_string(),
        "Home" => "{HOME}".to_string(),
        "End" => "{END}".to_string(),
        "PageUp" | "PgUp" | "Page_Up" => "{PGUP}".to_string(),
        "PageDown" | "PgDn" | "Page_Down" => "{PGDN}".to_string(),
        "ArrowUp" | "Up" => "{UP}".to_string(),
        "ArrowDown" | "Down" => "{DOWN}".to_string(),
        "ArrowLeft" | "Left" => "{LEFT}".to_string(),
        "ArrowRight" | "Right" => "{RIGHT}".to_string(),
        "space" | "Space" => " ".to_string(),
        other if other.len() == 1 && other.chars().all(|c| c.is_ascii_alphanumeric()) => {
            other.to_string()
        }
        other if other.len() <= 3
            && other.starts_with('F')
            && other[1..].parse::<u8>().map(|n| (1..=12).contains(&n)).unwrap_or(false) =>
        {
            format!("{{{other}}}")
        }
        _ => return None,
    };
    Some(mapped)
}

#[cfg(any(target_os = "macos", test))]
fn macos_virtual_keycode(k: &str) -> Option<u16> {
    match k {
        "Return" | "Enter" => Some(36),
        "Tab" => Some(48),
        "space" | "Space" => Some(49),
        "Backspace" | "BackSpace" => Some(51),
        "Escape" | "Esc" => Some(53),
        "Home" => Some(115),
        "PageUp" | "PgUp" | "Page_Up" => Some(116),
        "Delete" | "Del" => Some(117),
        "End" => Some(119),
        "PageDown" | "PgDn" | "Page_Down" => Some(121),
        "Left" | "ArrowLeft" => Some(123),
        "Right" | "ArrowRight" => Some(124),
        "Down" | "ArrowDown" => Some(125),
        "Up" | "ArrowUp" => Some(126),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysym_whitelist_blocks_injection_and_flags() {
        assert!(is_safe_keysym("Return"));
        assert!(is_safe_keysym("ctrl+c"));
        assert!(is_safe_keysym("alt+F4"));
        assert!(is_safe_keysym("Page_Up"));
        assert!(!is_safe_keysym(""));
        assert!(!is_safe_keysym("--window"));
        assert!(!is_safe_keysym("-k"));
        assert!(!is_safe_keysym("'); Start-Process calc; ('"));
        assert!(!is_safe_keysym("36\" & do shell script \"id"));
        assert!(!is_safe_keysym("ctrl++c"));
    }

    #[test]
    fn windows_and_macos_key_mappings_reject_arbitrary_strings() {
        assert_eq!(windows_sendkeys_token("Enter").as_deref(), Some("{ENTER}"));
        assert_eq!(windows_sendkeys_token("F5").as_deref(), Some("{F5}"));
        assert_eq!(windows_sendkeys_token("a").as_deref(), Some("a"));
        assert!(windows_sendkeys_token("F13").is_none());
        assert!(windows_sendkeys_token("'); calc; ('").is_none());
        assert_eq!(macos_virtual_keycode("Return"), Some(36));
        assert!(macos_virtual_keycode("0; do shell script").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn keys_get_their_x11_names() {
        assert_eq!(xdotool_key("Enter"), "Return");
        assert_eq!(xdotool_key("ctrl+shift+T"), "ctrl+shift+T");
        assert_eq!(xdotool_key("alt+F4"), "alt+F4");
        assert_eq!(xdotool_key("PageDown"), "Next");
    }
}
