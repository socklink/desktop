//! Facts about the computer, read without a shell.

use super::command::{home, read};
use super::Cancel;
use crate::agent::protocol::{Outcome, Topic};
use serde_json::{json, Value};

pub fn look_up(topic: Topic, cancel: &Cancel) -> Outcome {
    let found = match topic {
        Topic::Disk => disk(cancel),
        Topic::Memory => memory(cancel),
        Topic::Battery => battery(cancel),
        Topic::Date => date(cancel),
        Topic::Uptime => uptime(cancel),
        Topic::Network => network(cancel),
    };
    match found {
        Some((text, data)) => Outcome::ok(text).with(data),
        None => Outcome::failed("The computer doesn't tell that"),
    }
}

type Fact = Option<(String, Value)>;

#[cfg(windows)]
fn powershell(script: &str, cancel: &Cancel) -> Option<String> {
    read(&["powershell", "-NoProfile", "-NonInteractive", "-Command", script], cancel)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn size(bytes: u64) -> String {
    const GB: f64 = 1e9;
    let gb = bytes as f64 / GB;
    if gb >= 1000.0 {
        format!("{:.1} TB", gb / 1000.0)
    } else if gb >= 10.0 {
        format!("{gb:.0} GB")
    } else if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

fn share(what: &str, free: u64, total: u64) -> Fact {
    if total == 0 {
        return None;
    }
    let used = 100 - (free.min(total) as u128 * 100 / total as u128) as u64;
    Some((
        format!("{} of {} {what} free, {used}% used", size(free), size(total)),
        json!({ "free_bytes": free, "total_bytes": total, "used_percent": used }),
    ))
}

fn disk(cancel: &Cancel) -> Fact {
    #[cfg(unix)]
    {
        let home = home().unwrap_or_else(|| "/".into());
        let text = read(&["df", "-Pk", &home.to_string_lossy()], cancel)?;
        let (free, total) = parse_df(&text)?;
        share("disk space", free, total)
    }
    #[cfg(windows)]
    {
        let _ = home;
        let text = powershell("$d = Get-PSDrive ($env:SystemDrive[0]); \"$($d.Free) $($d.Free + $d.Used)\"", cancel)?;
        let mut n = text.split_whitespace().map(|n| n.parse().ok());
        share("disk space", n.next()??, n.next()??)
    }
}

/// Free and total bytes from `df -Pk`.
#[cfg(any(unix, test))]
fn parse_df(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().nth(1)?;
    let numbers: Vec<u64> = line.split_whitespace().skip(1).map_while(|n| n.parse().ok()).collect();
    Some((numbers.get(2)? * 1024, numbers.first()? * 1024))
}

fn memory(cancel: &Cancel) -> Fact {
    #[cfg(target_os = "linux")]
    {
        let _ = cancel;
        let (free, total) = parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
        share("memory", free, total)
    }
    #[cfg(target_os = "macos")]
    {
        let text = read(&["top", "-l", "1", "-n", "0"], cancel)?;
        let line = text.lines().find_map(|l| l.strip_prefix("PhysMem: "))?;
        Some((format!("Memory: {line}"), json!({})))
    }
    #[cfg(windows)]
    {
        let text = powershell("$o = Get-CimInstance Win32_OperatingSystem; \"$($o.FreePhysicalMemory) $($o.TotalVisibleMemorySize)\"", cancel)?;
        let mut n = text.split_whitespace().map(|n| n.parse::<u64>().ok());
        share("memory", n.next()?? * 1024, n.next()?? * 1024)
    }
}

/// Available and total bytes.
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        let line = text.lines().find_map(|l| l.strip_prefix(name))?;
        line.split_whitespace().next()?.parse::<u64>().ok().map(|kb| kb * 1024)
    };
    Some((field("MemAvailable:")?, field("MemTotal:")?))
}

fn battery(cancel: &Cancel) -> Fact {
    #[cfg(target_os = "linux")]
    {
        let _ = cancel;
        let none = Some(("This computer has no battery".to_string(), json!({ "present": false })));
        let Ok(supplies) = std::fs::read_dir("/sys/class/power_supply") else { return none };
        for supply in supplies.flatten() {
            let value = |name: &str| std::fs::read_to_string(supply.path().join(name)).map(|s| s.trim().to_string()).ok();
            // Mice and headphones report a battery too, with the scope "Device".
            if value("type").as_deref() != Some("Battery") || value("scope").as_deref() == Some("Device") {
                continue;
            }
            let Some(percent) = value("capacity").and_then(|c| c.parse::<u64>().ok()) else { continue };
            let status = value("status").unwrap_or_default();
            let how = match status.as_str() {
                "Charging" => ", charging",
                "Discharging" => ", not plugged in",
                "Full" | "Not charging" => ", plugged in",
                _ => "",
            };
            return Some((format!("Battery at {percent}%{how}"), json!({ "present": true, "percent": percent, "status": status })));
        }
        none
    }
    #[cfg(target_os = "macos")]
    {
        let text = read(&["pmset", "-g", "batt"], cancel)?;
        let line = text.lines().nth(1).and_then(|l| l.split('\t').nth(1)).unwrap_or("none in this computer");
        Some((format!("Battery: {line}"), json!({})))
    }
    #[cfg(windows)]
    {
        match powershell("(Get-CimInstance Win32_Battery).EstimatedChargeRemaining", cancel).and_then(|n| n.parse::<u64>().ok()) {
            Some(n) => Some((format!("Battery at {n}%"), json!({ "present": true, "percent": n }))),
            None => Some(("This computer has no battery".to_string(), json!({ "present": false }))),
        }
    }
}

fn date(cancel: &Cancel) -> Fact {
    #[cfg(unix)]
    let text = read(&["date", "+%A, %d %B %Y, %H:%M"], cancel)?;
    #[cfg(windows)]
    let text = powershell("Get-Date -Format 'dddd, dd MMMM yyyy, HH:mm'", cancel)?;
    Some((text.trim().to_string(), json!({ "unix": crate::system::now_unix() })))
}

fn uptime(cancel: &Cancel) -> Fact {
    #[cfg(target_os = "linux")]
    let seconds = {
        let _ = cancel;
        let text = std::fs::read_to_string("/proc/uptime").ok()?;
        text.split('.').next()?.parse::<u64>().ok()?
    };
    #[cfg(target_os = "macos")]
    let seconds = {
        // "{ sec = 1700000000, usec = 0 } ..."
        let text = read(&["sysctl", "-n", "kern.boottime"], cancel)?;
        let started: i64 = text.split("sec = ").nth(1)?.split(',').next()?.trim().parse().ok()?;
        (crate::system::now_unix() - started).max(0) as u64
    };
    #[cfg(windows)]
    let seconds = powershell("[int64]((Get-Date) - (Get-CimInstance Win32_OperatingSystem).LastBootUpTime).TotalSeconds", cancel)?
        .parse::<u64>()
        .ok()?;
    Some((format!("Running for {}", duration(seconds)), json!({ "seconds": seconds })))
}

fn duration(seconds: u64) -> String {
    let count = |n: u64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    let parts = [(days, "day"), (hours, "hour"), (minutes, "minute")];
    let shown: Vec<String> = parts.iter().filter(|(n, _)| *n > 0).take(2).map(|(n, unit)| count(*n, unit)).collect();
    if shown.is_empty() { "less than a minute".to_string() } else { shown.join(" and ") }
}

fn network(cancel: &Cancel) -> Fact {
    let _ = cancel;
    let Some(address) = crate::system::get_local_ip().filter(|ip| !ip.is_empty() && ip != "127.0.0.1") else {
        return Some(("Not connected to a network".to_string(), json!({ "connected": false })));
    };
    #[cfg(target_os = "linux")]
    if let Some(wifi) = read(&["nmcli", "-t", "-f", "TYPE,STATE,CONNECTION", "device"], cancel).and_then(|t| connection(&t)) {
        return Some((
            format!("Connected to {wifi}, address {address}"),
            json!({ "connected": true, "address": address, "name": wifi }),
        ));
    }
    Some((format!("Connected, address {address}"), json!({ "connected": true, "address": address })))
}

/// The first wired or wireless connection in nmcli's terse list.
#[cfg(any(target_os = "linux", test))]
fn connection(list: &str) -> Option<String> {
    list.lines().find_map(|l| {
        let mut parts = l.splitn(3, ':');
        let kind = parts.next()?;
        let connected = parts.next()? == "connected";
        let name = parts.next()?.replace("\\:", ":");
        (connected && matches!(kind, "wifi" | "ethernet")).then_some(name)
    })
}

/// Everything at once as the system prints it, which older phones show.
pub fn system_info() -> Result<String, String> {
    #[cfg(target_os = "linux")]
    let parts: &[(&str, &[&str])] =
        &[("OS: ", &["uname", "-a"]), ("Memory:\n", &["free", "-h"]), ("Disk:\n", &["df", "-h"])];
    #[cfg(target_os = "macos")]
    let parts: &[(&str, &[&str])] = &[("", &["system_profiler", "SPSoftwareDataType"])];
    #[cfg(target_os = "windows")]
    let parts: &[(&str, &[&str])] = &[("", &["systeminfo"])];

    let mut info = String::new();
    for (title, argv) in parts {
        if let Ok(out) = std::process::Command::new(argv[0]).args(&argv[1..]).output() {
            info.push_str(&format!("{title}{}\n", String::from_utf8_lossy(&out.stdout)));
        }
    }
    if info.is_empty() { Err("Could not retrieve system information".to_string()) } else { Ok(info) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_systems_tables() {
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/nvme0n1p2 1000000 750000 250000 75% /home\n";
        assert_eq!(parse_df(df), Some((250_000 * 1024, 1_000_000 * 1024)));
        assert_eq!(parse_df("nonsense"), None);
        assert_eq!(parse_meminfo("MemTotal: 12 kB\nMemFree: 1 kB\nMemAvailable: 6 kB\n"), Some((6144, 12_288)));
        assert_eq!(connection("wifi-p2p:disconnected:\nwifi:connected:Home\\: 5G\nloopback:connected:lo"), Some("Home: 5G".to_string()));
    }

    #[test]
    fn says_it_briefly() {
        assert_eq!(share("memory", 6_000_000_000, 12_000_000_000).unwrap().0, "6.0 GB of 12 GB memory free, 50% used");
        assert_eq!(duration(59), "less than a minute");
        assert_eq!(duration(3_660), "1 hour and 1 minute");
        assert_eq!(duration(2 * 86_400 + 5 * 3600 + 60), "2 days and 5 hours");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_topic_has_an_answer() {
        for topic in [Topic::Disk, Topic::Memory, Topic::Battery, Topic::Date, Topic::Uptime, Topic::Network] {
            let r = look_up(topic, &Cancel::default());
            println!("{topic:?}: {}", r.text);
            assert!(r.ok && !r.text.is_empty(), "{topic:?}");
        }
    }
}
