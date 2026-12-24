//! Finding files by name, and opening files, folders and web addresses with their usual app.

use super::apps;
use super::command::home;
use super::Job;
use crate::agent::protocol::Outcome;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const SEARCH_LIMIT: Duration = Duration::from_secs(6);
const MAX_FOUND: usize = 30;
/// Folders full of files nobody asks for by name.
const SKIPPED: &[&str] = &["node_modules", "target", "__pycache__", "venv"];

/// Files that are shown, never run, by whatever opens them.
const DOCUMENTS: &[&str] = &[
    "pdf", "epub", "txt", "md", "csv", "doc", "docx", "odt", "rtf", "xls", "xlsx", "ods", "ppt", "pptx", "odp",
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "heic", "avif", "tif", "tiff",
    "mp3", "wav", "flac", "ogg", "opus", "m4a", "aac", "mp4", "mkv", "webm", "mov", "avi",
];

#[derive(Debug, PartialEq)]
enum Place {
    Web(String),
    Path(PathBuf),
}

/// What `target` means: a web address, or something that exists on this computer.
fn place(target: &str) -> Result<Place, String> {
    let target = target.trim();
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err("That is nothing that can be opened".to_string());
    }
    let lower = target.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Ok(Place::Web(target.to_string()));
    }
    if lower.contains("://") {
        return Err("Only files, folders and web addresses can be opened".to_string());
    }
    // Resolved first, so that a link can't pass as something else.
    full_path(target).canonicalize().map(Place::Path).map_err(|_| format!("There is no {target}"))
}

/// Like a shell would read it, starting in the home folder.
fn full_path(text: &str) -> PathBuf {
    let home = home().unwrap_or_default();
    match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => home.join(rest.trim_start_matches(['/', '\\'])),
        _ => home.join(text),
    }
}

/// What the user is asked before `target` is opened: title and detail. None when it only shows
/// something: a folder, a document or the front page of a site. A longer address can carry data
/// out, and other files can be programs.
pub fn question(target: &str) -> Result<Option<(&'static str, String)>, String> {
    Ok(match place(target)? {
        Place::Web(address) if is_front_page(&address) => None,
        Place::Web(address) => Some(("Open a web address", address)),
        Place::Path(path) => {
            let kind = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
            // On a Mac an app is a folder.
            let shows = if path.is_dir() { kind != "app" } else { DOCUMENTS.contains(&kind.as_str()) };
            (!shows).then(|| ("Open a file", path.to_string_lossy().to_string()))
        }
    })
}

fn is_front_page(address: &str) -> bool {
    let host = address.split_once("://").map_or("", |(_, rest)| rest);
    let host = host.strip_suffix('/').unwrap_or(host);
    !host.is_empty() && host.len() <= 60 && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
}

pub fn open(target: &str, job: &Job) -> Outcome {
    let (what, name) = match place(target) {
        Ok(Place::Web(address)) => (address.clone(), address),
        Ok(Place::Path(path)) => {
            let name = path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy()).to_string();
            (path.to_string_lossy().to_string(), name)
        }
        Err(e) => return Outcome::failed(e),
    };
    if job.cancel.is_cancelled() {
        return Outcome::cancelled();
    }
    job.progress(&format!("Opening {name}"));
    match apps::open_with_default(&what) {
        Ok(()) => Outcome::ok(format!("Opened {name}")),
        Err(e) => Outcome::failed(format!("{name} could not be opened: {e}")),
    }
}

/// Files and folders whose names hold all the words, newest first. Hidden ones are left out.
pub fn find(name: &str, folder: Option<&str>, job: &Job) -> Outcome {
    let words: Vec<String> = name.split_whitespace().map(str::to_lowercase).collect();
    let start = full_path(folder.unwrap_or("~"));
    if !start.is_dir() {
        return Outcome::failed(format!("There is no folder {}", start.display()));
    }
    job.progress(&format!("Looking for {name}"));
    let (mut found, complete) = search(&start, &words, Instant::now() + SEARCH_LIMIT, &|| job.cancel.is_cancelled());
    if job.cancel.is_cancelled() {
        return Outcome::cancelled();
    }
    found.sort_by_key(|(_, changed)| std::cmp::Reverse(*changed));
    let more = found.len().saturating_sub(MAX_FOUND);
    found.truncate(MAX_FOUND);
    let mut lines: Vec<String> = found.iter().map(|(path, _)| path.to_string_lossy().to_string()).collect();
    if lines.is_empty() {
        lines.push(format!("Nothing named {name} was found"));
    }
    if more > 0 {
        lines.push(format!("[{more} older ones were left out]"));
    }
    if !complete {
        lines.push("[some deeper folders were not searched]".to_string());
    }
    Outcome::ok(lines.join("\n"))
}

/// Level by level, so that what is near the top is found first. False when it wasn't finished.
fn search(start: &Path, words: &[String], until: Instant, stop: &dyn Fn() -> bool) -> (Vec<(PathBuf, SystemTime)>, bool) {
    let mut found = Vec::new();
    let mut folders = VecDeque::from([start.to_path_buf()]);
    while let Some(folder) = folders.pop_front() {
        if Instant::now() > until || stop() {
            return (found, false);
        }
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            // The kind of a link is "link", so none is followed in circles.
            let is_folder = entry.file_type().is_ok_and(|t| t.is_dir());
            if name.starts_with('.') || (is_folder && SKIPPED.contains(&name.as_str())) {
                continue;
            }
            if words.iter().all(|w| name.contains(w.as_str())) {
                let changed = entry.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((entry.path(), changed));
            }
            if is_folder {
                folders.push_back(entry.path());
            }
        }
    }
    (found, true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("socklink-files-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn only_what_shows_something_opens_directly() {
        let dir = folder("open");
        for file in ["a.pdf", "run.sh", "tool", "x.desktop", "Photo.JPG"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        std::os::unix::fs::symlink(dir.join("run.sh"), dir.join("fake.pdf")).unwrap();
        let asks = |file: &str| question(&dir.join(file).to_string_lossy()).unwrap();
        for file in ["", "a.pdf", "Photo.JPG"] {
            assert_eq!(asks(file), None, "{file}");
        }
        for file in ["run.sh", "tool", "x.desktop"] {
            assert_eq!(asks(file), Some(("Open a file", dir.join(file).to_string_lossy().to_string())));
        }
        assert_eq!(asks("fake.pdf").unwrap().1, dir.join("run.sh").to_string_lossy(), "the file it leads to");
        assert!(question(&dir.join("gone.pdf").to_string_lossy()).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_front_pages_open_directly() {
        for a in ["https://youtube.com", "https://www.youtube.com/", "HTTP://localhost:3000"] {
            assert_eq!(question(a), Ok(None), "{a}");
        }
        for a in ["https://a.b/?q=secret", "https://a.b/c", "https://a.b#c", "https://me@a.b", "https://"] {
            assert_eq!(question(a), Ok(Some(("Open a web address", a.to_string()))), "{a}");
        }
        for a in ["file:///etc/passwd", "javascript://x", "ssh://host", "", "https://a.b\nc"] {
            assert!(question(a).is_err(), "{a}");
        }
    }

    #[test]
    fn finds_by_all_words_newest_first() {
        let dir = folder("find");
        std::fs::create_dir_all(dir.join("deep/node_modules")).unwrap();
        for file in ["Report May.txt", "deep/may report 2.txt", "report.txt", ".may report", "deep/node_modules/may report"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let old = std::fs::File::options().write(true).open(dir.join("Report May.txt")).unwrap();
        old.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        let r = find("report MAY", Some(&dir.to_string_lossy()), &Job::for_tests());
        assert_eq!(r.text, format!("{0}/deep/may report 2.txt\n{0}/Report May.txt", dir.display()));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
