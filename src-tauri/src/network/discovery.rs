//! UDP broadcast based device discovery.
//!
//! Periodically broadcasts a [`BroadcastMessage`] containing the local
//! IP and hostname so that peers on the same LAN can find this device.
//! Broadcasting can be paused at runtime by setting the `visible` flag to
//! `false`.

use std::net::UdpSocket;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::network::message::BroadcastMessage;
use crate::system::get_local_ip;

/// How often the discovery packet is sent while no phone is connected, so a phone that
/// has just joined the network is found quickly.
const BROADCAST_INTERVAL: Duration = Duration::from_secs(2);

/// How often it is sent while at least one phone has a live session. Connected phones
/// stop listening anyway; this only keeps a further phone able to find us. Phones also
/// reconnect on their own to the address they last used, so they rarely need it.
const BROADCAST_INTERVAL_CONNECTED: Duration = Duration::from_secs(15);

/// Spawn a background thread that keeps broadcasting this device's
/// presence on the given UDP `port`. The advertised `tcp_port` is
/// included in the payload so peers know where to open the sync
/// connection.
///
/// While a session is active (`active_connections` is non-empty) the packet is sent
/// less often, see [`BROADCAST_INTERVAL_CONNECTED`].
///
/// When `visible` is set to `false` the loop keeps running but skips
/// sending — so toggling back on is instant with no re-bind needed.
pub fn start_broadcast(
    port: u16,
    tcp_port: u16,
    device_id: String,
    name: String,
    visible: Arc<AtomicBool>,
    active_connections: Arc<Mutex<HashSet<String>>>,
) {
    thread::spawn(move || {
        let socket = match UdpSocket::bind("0.0.0.0:0") {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[discovery] Failed to bind UDP socket: {}", e);
                return;
            }
        };

        if let Err(e) = socket.set_broadcast(true) {
            eprintln!("[discovery] Failed to enable UDP broadcast: {}", e);
            return;
        }

        let broadcast_addr = format!("255.255.255.255:{}", port);
        println!("[discovery] Broadcasting on {}", broadcast_addr);

        loop {
            if visible.load(Ordering::Relaxed) {
                let msg = BroadcastMessage {
                    ip: get_local_ip().unwrap_or_else(|| "127.0.0.1".to_string()),
                    name: name.clone(),
                    port: tcp_port,
                    device_id: device_id.clone(),
                    os: std::env::consts::OS.to_string(),
                };

                match serde_json::to_string(&msg) {
                    Ok(serialized) => {
                        if let Err(e) = socket.send_to(serialized.as_bytes(), &broadcast_addr) {
                            eprintln!("[discovery] Failed to send broadcast: {}", e);
                        }
                    }
                    Err(e) => eprintln!("[discovery] Failed to serialize message: {}", e),
                }
            }

            let connected = active_connections
                .lock()
                .map(|set| !set.is_empty())
                .unwrap_or(false);
            thread::sleep(if connected {
                BROADCAST_INTERVAL_CONNECTED
            } else {
                BROADCAST_INTERVAL
            });
        }
    });
}
