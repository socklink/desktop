//! Opening installed apps. The name is only ever compared, never run: what starts is an entry
//! of the system's own app list.

use super::Job;
use crate::agent::protocol::Outcome;
use serde_json::json;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_LISTED: usize = 90;

#[derive(Debug, Clone, Default, PartialEq)]
struct App {
    /// What the system starts it by.
    id: String,
    name: String,
    /// Other words that describe it: file name, generic name, keywords.
    about: String,
}

pub fn open(wanted: &str, job: &Job) -> Outcome {
    let apps = installed();
    let Some(app) = find(&apps, wanted) else {
        let mut names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
        names.sort_unstable_by_key(|n| n.to_lowercase());
        names.dedup();
        names.truncate(MAX_LISTED);
        return Outcome::failed(format!("No installed app is called {wanted}")).with(json!({ "installed": names }));
    };
    if job.cancel.is_cancelled() {
        return Outcome::cancelled();
    }
    job.progress(&format!("Opening {}", app.name));
    match launch(app) {
        Ok(()) => Outcome::ok(format!("Opened {}", app.name)).with(json!({ "name": app.name })),
        Err(e) => Outcome::failed(format!("{} could not be opened: {e}", app.name)),
    }
}

/// By exact name, then part of the name, then description ignoring spaces ("vs code" is the
/// keyword "vscode"), then all words ("code editor").
fn find<'a>(apps: &'a [App], wanted: &str) -> Option<&'a App> {
    let name = wanted.trim().to_lowercase();
    let squashed = squash(&name);
    if squashed.is_empty() {
        return None;
    }
    let exact = apps.iter().find(|a| a.name.to_lowercase() == name);
    // The shortest name is the closest: "Chrome" is "Google Chrome", not its test version.
    let part = || apps.iter().filter(|a| a.name.to_lowercase().contains(&name)).min_by_key(|a| a.name.len());
    let described = || apps.iter().find(|a| a.descriptions().any(|d| squash(&d).contains(&squashed)));
    let all_words = || {
        apps.iter().find(|a| {
            let text = a.descriptions().collect::<Vec<_>>().join(" ").to_lowercase();
            let known: Vec<&str> = text.split(|c: char| !c.is_alphanumeric()).collect();
            name.split_whitespace().all(|w| known.contains(&w))
        })
    };
    exact.or_else(part).or_else(described).or_else(all_words)
}

impl App {
    fn descriptions(&self) -> impl Iterator<Item = String> + '_ {
        let words = self.about.split([';', '\n']).map(str::to_string);
        [self.name.clone()].into_iter().chain(words)
    }
}

fn squash(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Starts a program that outlives this app, and waits a moment to see whether it fails.
/// Opens a full path or a web address, which the caller has checked.
pub fn open_with_default(target: &str) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        start("open", &[target])
    } else if cfg!(target_os = "windows") {
        // It reports failure even when it works, so only a failed start counts.
        start("explorer.exe", &[target]).or_else(|e| if e.contains("ended with") { Ok(()) } else { Err(e) })
    } else {
        // A session of its own, so what it opens survives this app.
        start("setsid", &["--wait", "xdg-open", target])
    }
}

fn start(program: &str, args: &[&str]) -> Result<(), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{program} ended with {status}")),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    }
    // Still busy, which is no failure. Someone has to collect it when it ends.
    std::thread::spawn(move || child.wait());
    Ok(())
}

// ─── Linux: .desktop files ───────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn launch(app: &App) -> Result<(), String> {
    // A session of its own, so it survives this app.
    start("setsid", &["--wait", "gtk-launch", "--", &app.id])
}

#[cfg(target_os = "linux")]
fn installed() -> Vec<App> {
    let mut apps: Vec<App> = Vec::new();
    for file in desktop_files() {
        let Some(id) = file.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        // The first folder wins, as it does for the system: the user's own entries.
        if apps.iter().any(|a| a.id == id) {
            continue;
        }
        if let Some(app) = std::fs::read_to_string(&file).ok().and_then(|text| parse_entry(id, &text)) {
            apps.push(app);
        }
    }
    apps
}

/// The name users know an app by, from the id it gives itself, such as `org.gnome.Nautilus`.
#[cfg(target_os = "linux")]
pub fn name_of(id: &str) -> Option<String> {
    let file = format!("{id}.desktop");
    let found = desktop_folders().into_iter().map(|d| d.join(&file)).find(|f| f.is_file())?;
    entry_value(&std::fs::read_to_string(found).ok()?, "Name").map(str::to_string)
}

#[cfg(target_os = "linux")]
fn desktop_folders() -> Vec<std::path::PathBuf> {
    let home = super::command::home().unwrap_or_default();
    vec![
        home.join(".local/share/applications"),
        "/usr/local/share/applications".into(),
        "/usr/share/applications".into(),
        "/var/lib/snapd/desktop/applications".into(),
        "/var/lib/flatpak/exports/share/applications".into(),
        home.join(".local/share/flatpak/exports/share/applications"),
    ]
}

#[cfg(target_os = "linux")]
fn desktop_files() -> Vec<std::path::PathBuf> {
    fn collect(dir: &std::path::Path, depth: u32, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() && depth < 3 {
                collect(&path, depth + 1, out);
            } else if path.extension().is_some_and(|e| e == "desktop") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    desktop_folders().iter().for_each(|d| collect(d, 0, &mut out));
    out
}

/// None for entries that menus hide, too.
#[cfg(target_os = "linux")]
fn parse_entry(id: String, text: &str) -> Option<App> {
    let hidden = |key| entry_value(text, key).is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if hidden("NoDisplay") || hidden("Hidden") {
        return None;
    }
    let name = entry_value(text, "Name")?.to_string();
    let more = |key| entry_value(text, key).unwrap_or_default();
    let about = format!("{id}\n{}\n{}", more("GenericName"), more("Keywords"));
    Some(App { id, name, about })
}

/// A value from the main group; the groups after it describe extra actions.
#[cfg(target_os = "linux")]
fn entry_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .map(str::trim)
        .skip_while(|l| *l != "[Desktop Entry]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix('='))
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

// ─── macOS: app bundles ──────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
fn launch(app: &App) -> Result<(), String> {
    start("open", &["-a", &app.id])
}

#[cfg(target_os = "macos")]
fn installed() -> Vec<App> {
    let home = super::command::home().unwrap_or_default();
    let folders = [
        home.join("Applications"),
        "/Applications".into(),
        "/Applications/Utilities".into(),
        "/System/Applications".into(),
        "/System/Applications/Utilities".into(),
        // Finder lives here.
        "/System/Library/CoreServices".into(),
    ];
    let mut apps = Vec::new();
    for entry in folders.iter().filter_map(|f| std::fs::read_dir(f).ok()).flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "app") {
            let name = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
            apps.push(App { id: path.to_string_lossy().to_string(), name, about: String::new() });
        }
    }
    apps
}

// ─── Windows: the Start menu ─────────────────────────────────────────────────

#[cfg(target_os = "windows")]
fn launch(app: &App) -> Result<(), String> {
    // explorer reports failure even when it works, so only a failed start counts.
    match start("explorer.exe", &[&format!("shell:AppsFolder\\{}", app.id)]) {
        Err(e) if e.contains("ended with") => Ok(()),
        other => other,
    }
}

#[cfg(target_os = "windows")]
fn installed() -> Vec<App> {
    let script = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-StartApps | ForEach-Object { \"$($_.Name)`t$($_.AppID)\" }";
    let list = super::command::output_of(&["powershell", "-NoProfile", "-NonInteractive", "-Command", script]);
    list.lines()
        .filter_map(|l| l.trim_end().split_once('\t'))
        .map(|(name, id)| App { id: id.to_string(), name: name.to_string(), about: String::new() })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps() -> Vec<App> {
        let app = |id: &str, name: &str, about: &str| App {
            id: id.to_string(),
            name: name.to_string(),
            about: format!("{id}\n{about}"),
        };
        vec![
            app("org.gnome.Nautilus.Test", "Files Test Version", ""),
            app("org.gnome.Nautilus", "Files", "File Manager\nfolder;manager;explore;disk;"),
            app("code", "Visual Studio Code", "Text Editor\nvscode;"),
            app("google-chrome-beta", "Google Chrome (beta)", "Web Browser"),
            app("google-chrome", "Google Chrome", "Web Browser"),
            app("org.gnome.Settings", "Settings", "Preferences;Settings;"),
        ]
    }

    fn found(wanted: &str) -> Option<String> {
        find(&apps(), wanted).map(|a| a.id.clone())
    }

    #[test]
    fn matches_like_the_phone_did() {
        assert_eq!(found("files").as_deref(), Some("org.gnome.Nautilus"), "exact name first");
        assert_eq!(found(" Chrome ").as_deref(), Some("google-chrome"), "part of the name, the closest one");
        assert_eq!(found("vs code").as_deref(), Some("code"), "keyword without spaces");
        assert_eq!(found("file manager").as_deref(), Some("org.gnome.Nautilus"), "generic name");
        assert_eq!(found("folder explore").as_deref(), Some("org.gnome.Nautilus"), "all words");
        assert_eq!(found("nautilus").as_deref(), Some("org.gnome.Nautilus.Test"), "file name");
        assert_eq!(found("photoshop"), None);
        assert_eq!(found("folder photoshop"), None);
    }

    #[test]
    fn a_name_is_never_code_or_a_pattern() {
        for name in ["", "   ", "*", ".*", "$(reboot)", "files; reboot", "`id`", "--help", "/usr/bin/id", "'", "\""] {
            assert_eq!(found(name), None, "{name:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_only_the_main_group_of_an_entry() {
        let text = "# c\n[Desktop Entry]\nType=Application\nName=Files\nName[de]=Dateien\nKeywords=folder;\n\n[Desktop Action new-window]\nName=New Window\nNoDisplay=true\n";
        let app = parse_entry("x".to_string(), text).unwrap();
        assert_eq!((app.name.as_str(), app.about.as_str()), ("Files", "x\n\nfolder;"));
        assert!(parse_entry("x".to_string(), "[Desktop Entry]\nName=A\nNoDisplay=true\n").is_none());
        assert!(parse_entry("x".to_string(), "[Desktop Entry]\nName=A\nHidden=true\n").is_none());
        assert!(parse_entry("x".to_string(), "nonsense").is_none());
    }

    #[test]
    fn an_unknown_name_lists_what_is_installed() {
        let r = open("no such app, surely", &Job::for_tests());
        assert!(!r.ok && r.data["installed"].is_array());
    }
}
