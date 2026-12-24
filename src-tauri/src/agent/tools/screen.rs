//! Pictures of the screen, for the agent and for the terminal's older `action` messages.

use base64::Engine;
use std::process::Command;
use std::sync::Mutex;

const JPEG_QUALITY: u8 = 80;
const SMALLEST_WIDTH: u32 = 320;

/// Pixels of the last picture: the space x and y are given in.
static LAST_SIZE: Mutex<(u32, u32)> = Mutex::new((0, 0));

/// Size of the screen in pixels, as last seen. Zero until there was a picture on Wayland, where
/// nothing else tells it.
pub fn last_size() -> (u32, u32) {
    let size = *LAST_SIZE.lock().unwrap();
    #[cfg(target_os = "linux")]
    if size.0 == 0 && !crate::system::wayland_desktop::is_wayland() {
        return x11_size().unwrap_or(size);
    }
    size
}

#[cfg(target_os = "linux")]
fn x11_size() -> Option<(u32, u32)> {
    let out = Command::new("xdotool").arg("getdisplaygeometry").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut numbers = text.split_whitespace().map(|n| n.parse().ok());
    Some((numbers.next()??, numbers.next()??))
}

/// The screen as base64 JPEG, scaled down to `max_width`.
pub fn picture(max_width: Option<u32>) -> Result<String, String> {
    let png = capture()?;
    let (jpeg, size) = to_jpeg(&png, max_width)?;
    *LAST_SIZE.lock().unwrap() = size;
    Ok(base64::engine::general_purpose::STANDARD.encode(jpeg))
}

/// The JPEG and the original size.
fn to_jpeg(png: &[u8], max_width: Option<u32>) -> Result<(Vec<u8>, (u32, u32)), String> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(|e| format!("the screenshot can't be read: {e}"))?
        .into_rgb8();
    let size = image.dimensions();
    let width = max_width.unwrap_or(size.0).max(SMALLEST_WIDTH);
    let image = if width < size.0 {
        let height = (size.1 as u64 * width as u64 / size.0 as u64).max(1) as u32;
        image::imageops::thumbnail(&image, width, height)
    } else {
        image
    };
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode_image(&image)
        .map_err(|e| format!("the screenshot can't be compressed: {e}"))?;
    Ok((jpeg, size))
}

/// The whole screen as PNG.
pub fn capture() -> Result<Vec<u8>, String> {
    #[cfg(target_os = "linux")]
    {
        use crate::system::wayland_desktop::{is_wayland, run, Reply, Request};
        if is_wayland() {
            return match run(Request::Screenshot)? {
                Reply::Png(png) => Ok(png),
                Reply::Done => Err("the desktop portal sent no picture".to_string()),
            };
        }
        capture_x11()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let scratch = ScratchDir::new()?;
        let path = scratch.file("screenshot.png");
        #[cfg(target_os = "macos")]
        let result = Command::new("screencapture").arg("-x").arg(&path).output();
        #[cfg(target_os = "windows")]
        let result = Command::new("powershell")
            .env("SOCKLINK_OUT", &path)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Windows.Graphics.Capture.ScreenCapture]::CaptureDisplay() | Export-Clixml -LiteralPath $env:SOCKLINK_OUT",
            ])
            .output();
        result.map_err(|e| format!("Screenshot failed: {e}"))?;
        std::fs::read(&path).map_err(|e| format!("Failed to read screenshot file: {e}"))
    }
}

/// Tries the usual screenshot programs in turn.
#[cfg(target_os = "linux")]
fn capture_x11() -> Result<Vec<u8>, String> {
    let scratch = ScratchDir::new()?;
    let path = scratch.file("screenshot.png");
    let mut problems = Vec::new();
    let mut attempt = |argv: &[&str]| -> Option<Vec<u8>> {
        let _ = std::fs::remove_file(&path);
        match Command::new("timeout").args(argv).output() {
            Ok(out) => {
                // flameshot writes to its output, the others to the file.
                let png = if out.stdout.starts_with(b"\x89PNG") { Some(out.stdout) } else { std::fs::read(&path).ok() };
                if png.is_none() {
                    let why = String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect::<String>();
                    problems.push(format!("{}: {}", argv[1], if why.is_empty() { "no picture" } else { &why }));
                }
                png
            }
            Err(e) => {
                problems.push(format!("{}: {e}", argv[1]));
                None
            }
        }
    };

    let mut png = attempt(&["5", "flameshot", "full", "-r"]);
    let is_gnome = std::env::var("XDG_CURRENT_DESKTOP").map(|v| v.to_uppercase().contains("GNOME")).unwrap_or(false);
    if is_gnome {
        png = png
            .or_else(|| {
                attempt(&[
                    "3", "gdbus", "call", "--session", "--dest", "org.gnome.Shell.Screenshot",
                    "--object-path", "/org/gnome/Shell/Screenshot",
                    "--method", "org.gnome.Shell.Screenshot.Screenshot", "true", "false", &path,
                ])
            })
            .or_else(|| attempt(&["3", "gnome-screenshot", "-f", &path]));
    }
    png.or_else(|| attempt(&["3", "scrot", &path]))
        .ok_or_else(|| format!("Screenshot capture failed. Errors: {}", problems.join("; ")))
}

/// Private (0700), uniquely named scratch directory that is removed on drop, so screen
/// captures never sit in a predictable, world-readable path such as `/tmp/screenshot.png`.
struct ScratchDir(std::path::PathBuf);

impl ScratchDir {
    fn new() -> Result<Self, String> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self::inside(&base)
    }

    fn inside(base: &std::path::Path) -> Result<Self, String> {
        use rand::RngExt as _;
        let suffix: String = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(12)
            .map(char::from)
            .collect();
        let dir = base.join(format!("socklink-{suffix}"));
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();
        // create (not create_all) fails if the name already exists, so a
        // pre-planted directory or symlink is never reused.
        builder.create(&dir).map_err(|e| format!("No place for the screenshot: {e}"))?;
        Ok(Self(dir))
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_folders_are_private_and_removed() {
        let scratch = ScratchDir::inside(&std::env::temp_dir()).unwrap();
        let dir = scratch.0.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(scratch);
        assert!(!dir.exists());
        assert!(ScratchDir::inside(&dir).is_err(), "fails instead of trying forever");
    }

    #[test]
    fn pictures_shrink_but_keep_their_original_size() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(1920, 1080, image::Rgba([10, 200, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let size_of = |jpeg: &[u8]| image::load_from_memory(jpeg).unwrap().into_rgb8().dimensions();
        let (jpeg, size) = to_jpeg(&png, Some(960)).unwrap();
        assert_eq!((size, size_of(&jpeg)), ((1920, 1080), (960, 540)));
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        let (jpeg, _) = to_jpeg(&png, None).unwrap();
        assert_eq!(size_of(&jpeg), (1920, 1080));
        let (jpeg, _) = to_jpeg(&png, Some(9999)).unwrap();
        assert_eq!(size_of(&jpeg), (1920, 1080), "never enlarged");
        assert!(to_jpeg(b"not a picture", None).is_err());
    }
}
