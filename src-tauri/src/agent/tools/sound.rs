//! Volume and playback.

use crate::agent::protocol::{Media, Outcome, Volume};
use crate::system::media::{adjust_system_volume, get_media_state, get_system_volume, send_media_command, set_system_volume};
use std::time::Duration;

pub fn volume(change: Volume) -> Outcome {
    let done = match change {
        Volume::Read => Ok(()),
        Volume::Set(percent) => set_system_volume(f64::from(percent) / 100.0),
        Volume::Up => adjust_system_volume(true),
        Volume::Down => adjust_system_volume(false),
    };
    if let Err(e) = done {
        return Outcome::failed(format!("The volume could not be changed: {e}"));
    }
    match get_system_volume() {
        Some((_, true)) => Outcome::ok("The sound is muted"),
        Some((level, false)) => Outcome::ok(format!("The volume is {:.0} percent", level * 100.0)),
        None if change == Volume::Read => Outcome::failed("The volume could not be read"),
        None => Outcome::ok("Changed the volume"),
    }
}

pub fn media(action: Media) -> Outcome {
    let command = match action {
        Media::PlayPause => "PlayPause",
        Media::Next => "Next",
        Media::Previous => "Prev",
    };
    if let Err(e) = send_media_command(command, None) {
        return Outcome::failed(e);
    }
    // Players need a moment before they tell their new state.
    std::thread::sleep(Duration::from_millis(400));
    Outcome::ok(match get_media_state() {
        Some(now) => {
            let state = if now.is_playing { "Playing" } else { "Paused" };
            let by = if now.artist.is_empty() { String::new() } else { format!(" by {}", now.artist) };
            format!("{state}: {}{by}", if now.title.is_empty() { &now.player } else { &now.title })
        }
        None => "Done".to_string(),
    })
}
