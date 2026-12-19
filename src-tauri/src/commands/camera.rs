use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tauri::{Emitter, Manager, State};
use crate::app::AppState;

#[tauri::command]
pub async fn get_camera_stream_state(
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let running_guard = state.virtual_camera_running.lock().unwrap();
    Ok(running_guard.is_some())
}

#[tauri::command]
pub async fn toggle_camera_stream(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    start: bool,
) -> Result<(), String> {
    if !start {
        let _ = stop_virtual_camera(state.clone()).await;
        let _ = app.emit("camera-stream-state-changed", serde_json::json!({
            "streaming": false,
        }));
    }

    let mut active_streams = state.active_streams.lock().unwrap();
    if let Some(stream) = active_streams.get_mut(&device_id) {
        let message = if start {
            crate::network::protocol::ServerMessage::StartCameraStream
        } else {
            crate::network::protocol::ServerMessage::StopCameraStream
        };
        let _ = crate::network::protocol::write_line_json(stream, &message);
        Ok(())
    } else if !start {
        Ok(())
    } else {
        Err("Device is not connected".into())
    }
}

#[tauri::command]
pub async fn update_camera_config(
    state: State<'_, AppState>,
    device_id: String,
    is_front: Option<bool>,
    resolution: Option<String>,
    fps: Option<i32>,
    rotation: Option<i32>,
    use_adb: Option<bool>,
) -> Result<(), String> {
    let mut active_streams = state.active_streams.lock().unwrap();
    if let Some(stream) = active_streams.get_mut(&device_id) {
        let message = crate::network::protocol::ServerMessage::UpdateCameraConfig {
            is_front,
            resolution,
            fps,
            rotation,
            use_adb,
        };
        crate::network::protocol::write_line_json(stream, &message)?;
        Ok(())
    } else {
        Err("Device is not connected".into())
    }
}

#[tauri::command]
pub async fn request_camera_config(
    state: State<'_, AppState>,
    device_id: String,
) -> Result<(), String> {
    let mut active_streams = state.active_streams.lock().unwrap();
    if let Some(stream) = active_streams.get_mut(&device_id) {
        let message = crate::network::protocol::ServerMessage::RequestCameraConfig;
        crate::network::protocol::write_line_json(stream, &message)?;
        Ok(())
    } else {
        Err("Device is not connected".into())
    }
}

fn create_command(program: &str) -> std::process::Command {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new(program);
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        cmd
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new(program)
    }
}

fn find_adb_path() -> String {
    let adb_name = if cfg!(target_os = "windows") { "adb.exe" } else { "adb" };

    // 1. Try raw "adb" in PATH
    if create_command(adb_name).arg("--version").output().is_ok() {
        return adb_name.to_string();
    }

    // 2. Try standard Android SDK paths
    #[cfg(not(target_os = "windows"))]
    if let Ok(home) = std::env::var("HOME") {
        let sdk_path = format!("{}/Android/Sdk/platform-tools/adb", home);
        if std::path::Path::new(&sdk_path).exists() {
            return sdk_path;
        }
        // Check other common Unix/macOS locations
        for path in &[
            "/usr/bin/adb", 
            "/usr/local/bin/adb", 
            "/opt/android-sdk/platform-tools/adb",
            "/Library/Android/sdk/platform-tools/adb" // macOS default
        ] {
            if std::path::Path::new(path).exists() {
                return path.to_string();
            }
        }
    }

    #[cfg(target_os = "windows")]
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let sdk_path = format!("{}\\Android\\Sdk\\platform-tools\\adb.exe", local_app_data);
        if std::path::Path::new(&sdk_path).exists() {
            return sdk_path;
        }
    }

    adb_name.to_string()
}

/// Maximum buffered MJPEG bytes per frame before rejecting the stream (prevents OOM DoS).
const MAX_MJPEG_BUFFER_BYTES: usize = 16 * 1024 * 1024;
/// Maximum allowed camera frame width/height in pixels.
const MAX_CAMERA_DIM: usize = 4096;

#[tauri::command]
pub async fn get_camera_preview_url(
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    Ok(state.camera_preview_url.lock().unwrap().clone())
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Validates an HTTP GET request head against the per-session preview token and
/// rejects cross-origin browser requests carrying an untrusted `Origin` header.
fn verify_preview_http_head(head: &str, expected_token: &str) -> bool {
    let mut lines = head.lines();
    let Some(request_line) = lines.next() else {
        return false;
    };
    let Some(raw_target) = request_line
        .strip_prefix("GET /")
        .and_then(|rest| rest.split(' ').next())
    else {
        return false;
    };
    let token_part = raw_target.split('?').next().unwrap_or("");
    if !ct_eq_bytes(token_part.as_bytes(), expected_token.as_bytes()) {
        return false;
    }

    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("origin") {
                let origin = val.trim();
                let allowed = matches!(
                    origin,
                    "tauri://localhost"
                        | "http://tauri.localhost"
                        | "https://tauri.localhost"
                        | "http://localhost:1420"
                );
                if !allowed {
                    return false;
                }
            }
        }
    }
    true
}

async fn authorize_preview_socket(
    socket: &mut tokio::net::TcpStream,
    expected_token: &str,
) -> bool {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    let read_head = async {
        while buf.len() < 2048 && !buf.ends_with(b"\r\n\r\n") {
            match socket.read(&mut byte).await {
                Ok(1) => buf.push(byte[0]),
                _ => return false,
            }
        }
        buf.ends_with(b"\r\n\r\n")
    };

    let head_ok = matches!(
        tokio::time::timeout(std::time::Duration::from_secs(3), read_head).await,
        Ok(true)
    );
    if !head_ok {
        return false;
    }

    let head = String::from_utf8_lossy(&buf);
    if verify_preview_http_head(&head, expected_token) {
        true
    } else {
        let _ = socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        false
    }
}

/// Called from the network session (not exposed to the webview).
pub async fn start_virtual_camera(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    port: u16,
    use_adb: bool,
    token: String,
    mut tls_stream_rx: Option<tokio::sync::mpsc::Receiver<std::net::TcpStream>>,
) -> Result<(), String> {
    let mut running_guard = state.virtual_camera_running.lock().unwrap();
    if running_guard.is_some() {
        return Ok(()); // Already running
    }

    if use_adb {
        let adb_cmd = find_adb_path();
        println!("[camera] Setting up ADB port forwarding: {} forward tcp:40000 tcp:{}", adb_cmd, port);
        let output = create_command(&adb_cmd)
            .args(&["forward", "tcp:40000", &format!("tcp:{}", port)])
            .output();
        match output {
            Ok(out) if out.status.success() => {
                println!("[camera] ADB port forwarding set up successfully");
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).to_string();
                eprintln!("[camera] ADB port forwarding failed: {}", err);
                return Err(format!("ADB forward failed: {}", err));
            }
            Err(e) => {
                eprintln!("[camera] Failed to execute adb command (path: {}): {}", adb_cmd, e);
                return Err(format!("Failed to execute adb (path: {}): {e}. Please ensure ADB is installed.", adb_cmd));
            }
        }
    }

    // Start ephemeral authenticated loopback preview server (127.0.0.1:0/<preview_token>)
    let std_preview_listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| {
        *state.pending_camera_stream.lock().unwrap() = None;
        format!("Failed to bind local preview server: {e}")
    })?;
    std_preview_listener.set_nonblocking(true).map_err(|e| {
        *state.pending_camera_stream.lock().unwrap() = None;
        format!("Failed to configure local preview server: {e}")
    })?;
    let preview_port = std_preview_listener
        .local_addr()
        .map_err(|e| {
            *state.pending_camera_stream.lock().unwrap() = None;
            format!("Failed to read local preview port: {e}")
        })?
        .port();
    let preview_listener =
        tokio::net::TcpListener::from_std(std_preview_listener).map_err(|e| {
            *state.pending_camera_stream.lock().unwrap() = None;
            format!("Failed to register local preview server: {e}")
        })?;
    let preview_token: String = {
        use rand::RngExt as _;
        rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(43)
            .map(char::from)
            .collect()
    };
    let preview_url = format!("http://127.0.0.1:{preview_port}/{preview_token}");
    *state.camera_preview_url.lock().unwrap() = Some(preview_url.clone());
    let _ = app.emit(
        "camera-preview-url-changed",
        serde_json::json!({ "preview_url": preview_url }),
    );

    let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    *running_guard = Some(cancel_tx);
    drop(running_guard);

    let (preview_stop_tx, mut preview_stop_rx) = tokio::sync::watch::channel(false);
    let (preview_tx, _) = tokio::sync::broadcast::channel::<Vec<u8>>(2);
    let preview_tx_server = preview_tx.clone();
    let preview_token_server = preview_token.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = preview_stop_rx.changed() => {
                    if *preview_stop_rx.borrow() {
                        break;
                    }
                }
                accept_res = preview_listener.accept() => {
                    let Ok((mut socket, _)) = accept_res else {
                        break;
                    };
                    let mut rx = preview_tx_server.subscribe();
                    let expected = preview_token_server.clone();
                    let mut client_stop_rx = preview_stop_rx.clone();
                    tokio::spawn(async move {
                        if !authorize_preview_socket(&mut socket, &expected).await {
                            return;
                        }
                        let header = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\nCache-Control: no-cache, no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n";
                        if socket.write_all(header.as_bytes()).await.is_err() {
                            return;
                        }
                        let boundary_prefix = b"--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ";
                        let crlf2 = b"\r\n\r\n";
                        loop {
                            tokio::select! {
                                _ = client_stop_rx.changed() => {
                                    if *client_stop_rx.borrow() {
                                        break;
                                    }
                                }
                                frame_res = rx.recv() => {
                                    let Ok(jpeg) = frame_res else { break; };
                                    if socket.write_all(boundary_prefix).await.is_err() { break; }
                                    if socket.write_all(jpeg.len().to_string().as_bytes()).await.is_err() { break; }
                                    if socket.write_all(crlf2).await.is_err() { break; }
                                    if socket.write_all(&jpeg).await.is_err() { break; }
                                    if socket.write_all(b"\r\n").await.is_err() { break; }
                                }
                            }
                        }
                    });
                }
            }
        }
    });

    let virtual_camera_running = state.virtual_camera_running.clone();
    let app_handle = app.clone();
    let latest_frame = state.latest_camera_frame.clone();
    tokio::spawn(async move {
        println!("[camera] Starting virtual camera background thread...");

        let cleanup_on_driver_err = |app_handle: &tauri::AppHandle| {
            let state = app_handle.state::<AppState>();
            *state.pending_camera_stream.lock().unwrap() = None;
            *state.camera_preview_url.lock().unwrap() = None;
            let mut active_streams = state.active_streams.lock().unwrap();
            for stream in active_streams.values_mut() {
                let message = crate::network::protocol::ServerMessage::StopCameraStream;
                let _ = crate::network::protocol::write_line_json(stream, &message);
            }
            let mut guard = state.virtual_camera_running.lock().unwrap();
            *guard = None;
        };

        #[cfg(target_os = "linux")]
        {
            let _ = app_handle.emit(
                "virtual-camera-state-changed",
                serde_json::json!({
                    "active": false,
                    "error": "Preparing driver (check for password prompt)...",
                }),
            );
            if let Err(e) = prepare_linux_driver() {
                eprintln!("[camera] Driver preparation failed: {e}");
                let _ = app_handle.emit(
                    "virtual-camera-state-changed",
                    serde_json::json!({
                        "active": false,
                        "error": format!("Driver initialization failed: {e}"),
                    }),
                );
                let _ = preview_stop_tx.send(true);
                cleanup_on_driver_err(&app_handle);
                return;
            }
        }

        #[cfg(target_os = "windows")]
        {
            let _ = app_handle.emit(
                "virtual-camera-state-changed",
                serde_json::json!({
                    "active": false,
                    "error": "Preparing driver (check for administrator prompt)...",
                }),
            );
            if let Err(e) = prepare_windows_driver(&app_handle) {
                eprintln!("[camera] Driver preparation failed: {e}");
                let _ = app_handle.emit(
                    "virtual-camera-state-changed",
                    serde_json::json!({
                        "active": false,
                        "error": format!("Driver initialization failed: {e}"),
                    }),
                );
                let _ = preview_stop_tx.send(true);
                cleanup_on_driver_err(&app_handle);
                return;
            }
        }

        let mut retry_count = 0;
        let max_retries = if use_adb { 5 } else { 3 };

        loop {
            let is_cancelled = match cancel_rx.try_recv() {
                Ok(_) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => true,
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
            };
            if is_cancelled {
                println!("[camera] Virtual camera stream cancelled.");
                break;
            }

            println!("[camera] Connecting to camera stream (attempt {}/{})...", retry_count + 1, max_retries);

            match run_virtual_camera_loop(
                app_handle.clone(),
                use_adb,
                token.clone(),
                tls_stream_rx.as_mut(),
                latest_frame.clone(),
                preview_tx.clone(),
                &mut cancel_rx,
            )
            .await
            {
                Ok(_) => {
                    println!("[camera] Virtual camera stream closed.");
                    break;
                }
                Err(e) => {
                    eprintln!("[camera] Virtual camera loop error: {e}");

                    let is_cancelled_during = match cancel_rx.try_recv() {
                        Ok(_) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => true,
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
                    };
                    if is_cancelled_during {
                        println!("[camera] Virtual camera stream cancelled after error.");
                        break;
                    }

                    retry_count += 1;
                    if retry_count >= max_retries {
                        let _ = app_handle.emit(
                            "virtual-camera-state-changed",
                            serde_json::json!({
                                "active": false,
                                "error": format!("Failed after {} attempts: {}", max_retries, e),
                            }),
                        );
                        break;
                    }

                    let _ = app_handle.emit(
                        "virtual-camera-state-changed",
                        serde_json::json!({
                            "active": false,
                            "error": format!("Connection lost. Retrying in 2s ({}/{})...", retry_count, max_retries),
                        }),
                    );

                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
        println!("[camera] Virtual camera background thread stopped.");

        let _ = preview_stop_tx.send(true);
        {
            let state = app_handle.state::<AppState>();
            *state.pending_camera_stream.lock().unwrap() = None;
            *state.camera_preview_url.lock().unwrap() = None;
        }
        let _ = app_handle.emit(
            "camera-preview-url-changed",
            serde_json::json!({ "preview_url": null }),
        );

        let mut guard = virtual_camera_running.lock().unwrap();
        *guard = None;
        drop(guard);

        if use_adb {
            let adb_cmd = find_adb_path();
            println!("[camera] Removing ADB port forwarding: {} forward --remove tcp:40000", adb_cmd);
            let _ = create_command(&adb_cmd)
                .args(&["forward", "--remove", "tcp:40000"])
                .output();
        }

        let _ = app_handle.emit(
            "virtual-camera-state-changed",
            serde_json::json!({
                "active": false,
                "error": null,
            }),
        );
    });

    Ok(())
}


#[tauri::command]
pub async fn stop_virtual_camera(state: State<'_, AppState>) -> Result<(), String> {
    *state.pending_camera_stream.lock().unwrap() = None;
    *state.camera_preview_url.lock().unwrap() = None;
    let mut running_guard = state.virtual_camera_running.lock().unwrap();
    if let Some(cancel_tx) = running_guard.take() {
        let _ = cancel_tx.send(());
    }
    Ok(())
}

async fn run_virtual_camera_loop(
    app: tauri::AppHandle,
    use_adb: bool,
    token: String,
    tls_stream_rx: Option<&mut tokio::sync::mpsc::Receiver<std::net::TcpStream>>,
    latest_frame: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    preview_tx: tokio::sync::broadcast::Sender<Vec<u8>>,
    cancel_rx: &mut tokio::sync::oneshot::Receiver<()>,
) -> Result<(), String> {
    let stream = if use_adb {
        let url = "127.0.0.1:40000";
        let stream_future = tokio::net::TcpStream::connect(url);
        let mut s = tokio::time::timeout(std::time::Duration::from_secs(5), stream_future)
            .await
            .map_err(|_| format!("Connection timeout to ADB MJPEG server at {url}"))?
            .map_err(|e| format!("Failed to connect to ADB MJPEG server at {url}: {e}"))?;

        let request = format!(
            "GET /{} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            token, url
        );
        let write_future = s.write_all(request.as_bytes());
        tokio::time::timeout(std::time::Duration::from_secs(5), write_future)
            .await
            .map_err(|_| "Timeout sending HTTP GET request".to_string())?
            .map_err(|e| format!("Failed to send HTTP GET: {e}"))?;
        s
    } else {
        let rx = tls_stream_rx.ok_or_else(|| "Missing TLS camera stream receiver".to_string())?;
        let std_stream = tokio::select! {
            _ = &mut *cancel_rx => {
                return Ok(());
            }
            recv_res = tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv()) => {
                recv_res
                    .map_err(|_| "Timed out waiting for encrypted camera stream from phone".to_string())?
                    .ok_or_else(|| "Encrypted camera channel closed".to_string())?
            }
        };
        std_stream
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure nonblocking camera stream: {e}"))?;
        let mut s = tokio::net::TcpStream::from_std(std_stream)
            .map_err(|e| format!("Failed to wrap camera stream: {e}"))?;
        tokio::time::timeout(std::time::Duration::from_secs(5), s.write_all(b"OK\n"))
            .await
            .map_err(|_| "Timeout acknowledging encrypted camera stream".to_string())?
            .map_err(|e| format!("Failed to acknowledge encrypted camera stream: {e}"))?;
        let _ = s.flush().await;
        s
    };

    let mut reader = tokio::io::BufReader::with_capacity(65536, stream);
    let mut buffer = Vec::with_capacity(131072);
    let mut chunk = vec![0u8; 65536];

    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(2);
    let app_worker = app.clone();

    // Spawn a dedicated blocking worker for fast JPEG decoding & virtual camera feeding
    let worker_handle = tokio::task::spawn_blocking(move || {
        let mut current_dim: Option<(u32, u32)> = None;
        #[cfg(target_os = "linux")]
        let mut linux_cam: Option<linux_cam::LinuxVirtualCamera> = None;
        #[cfg(target_os = "linux")]
        let mut yuyv_converter = FastRgbToYuyv::new(0, 0);

        #[cfg(target_os = "windows")]
        let mut win_cam: Option<win_cam::WinVirtualCamera> = None;
        #[cfg(target_os = "windows")]
        let mut nv12_converter = FastRgbToNv12::new(0, 0);

        let mut rgb_buffer: Vec<u8> = Vec::new();

        while let Some(jpeg_bytes) = frame_rx.blocking_recv() {
            let options = zune_jpeg::zune_core::options::DecoderOptions::default()
                .jpeg_set_out_colorspace(zune_jpeg::zune_core::colorspace::ColorSpace::RGB)
                .set_max_width(MAX_CAMERA_DIM)
                .set_max_height(MAX_CAMERA_DIM);
            let mut decoder = zune_jpeg::JpegDecoder::new_with_options(&jpeg_bytes, options);
            if decoder.decode_headers().is_err() {
                continue;
            }
            let info = match decoder.info() {
                Some(i) => i,
                None => continue,
            };
            let src_w = info.width as usize;
            let src_h = info.height as usize;
            if src_w < 2 || src_h < 2 || src_w > MAX_CAMERA_DIM || src_h > MAX_CAMERA_DIM {
                continue;
            }
            let req_size = match src_w.checked_mul(src_h).and_then(|px| px.checked_mul(3)) {
                Some(sz) => decoder.output_buffer_size().unwrap_or(sz).max(sz),
                None => continue,
            };
            if rgb_buffer.len() < req_size {
                rgb_buffer.resize(req_size, 0);
            }
            if decoder.decode_into(&mut rgb_buffer).is_err() {
                continue;
            }
            // Subsampled YUYV / NV12 formats require even width and height.
            let w = src_w & !1;
            let h = src_h & !1;
            let src_stride = src_w * 3;

            let new_dim = (w as u32, h as u32);
            if current_dim != Some(new_dim) {
                current_dim = Some(new_dim);
                #[cfg(target_os = "linux")]
                {
                    linux_cam = None;
                    match linux_cam::LinuxVirtualCamera::create(w as u32, h as u32) {
                        Ok(c) => {
                            linux_cam = Some(c);
                            let _ = app_worker.emit(
                                "virtual-camera-state-changed",
                                serde_json::json!({
                                    "active": true,
                                    "error": null,
                                }),
                            );
                        }
                        Err(e) => {
                            eprintln!("[camera] Failed to create virtual camera: {e}");
                            let _ = app_worker.emit(
                                "virtual-camera-state-changed",
                                serde_json::json!({
                                    "active": false,
                                    "error": format!("Failed to create virtual camera: {e}"),
                                }),
                            );
                        }
                    }
                }
                #[cfg(target_os = "windows")]
                {
                    win_cam = None;
                    match win_cam::WinVirtualCamera::create(w as u32, h as u32) {
                        Ok(c) => {
                            win_cam = Some(c);
                            let _ = app_worker.emit(
                                "virtual-camera-state-changed",
                                serde_json::json!({
                                    "active": true,
                                    "error": null,
                                }),
                            );
                        }
                        Err(e) => {
                            eprintln!("[camera] Failed to create virtual camera: {e}");
                            let _ = app_worker.emit(
                                "virtual-camera-state-changed",
                                serde_json::json!({
                                    "active": false,
                                    "error": format!("Failed to create virtual camera: {e}"),
                                }),
                            );
                        }
                    }
                }
            }

            #[cfg(target_os = "linux")]
            {
                if let Some(ref mut c) = linux_cam {
                    let yuyv = yuyv_converter.convert_strided(&rgb_buffer, src_stride, w, h);
                    let _ = c.send(yuyv);
                }
            }

            #[cfg(target_os = "windows")]
            {
                if let Some(ref mut c) = win_cam {
                    let nv12 = nv12_converter.convert_strided(&rgb_buffer, src_stride, w, h);
                    let _ = c.send(nv12);
                }
            }
        }
    });

    let mut result = Ok(());

    loop {
        tokio::select! {
            _ = &mut *cancel_rx => {
                break;
            }
            read_res = tokio::time::timeout(std::time::Duration::from_secs(15), reader.read(&mut chunk)) => {
                let bytes_read = match read_res {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => {
                        result = Err(format!("Read error: {e}"));
                        break;
                    }
                    Err(_) => {
                        result = Err("Read timeout: no camera data received for 15 seconds".into());
                        break;
                    }
                };
                if bytes_read == 0 {
                    result = Err("Camera stream ended by peer".into());
                    break;
                }
                if buffer.len().saturating_add(bytes_read) > MAX_MJPEG_BUFFER_BYTES {
                    result = Err("Camera frame exceeded maximum allowed size".into());
                    break;
                }
                buffer.extend_from_slice(&chunk[..bytes_read]);

                while let Some(start_idx) = find_subsequence(&buffer, &[0xFF, 0xD8]) {
                    if start_idx > 0 {
                        buffer.drain(0..start_idx);
                        continue;
                    }

                    if let Some(end_idx) = find_subsequence(&buffer, &[0xFF, 0xD9]) {
                        let actual_end_idx = end_idx + 2;
                        let jpeg_bytes = buffer[0..actual_end_idx].to_vec();

                        {
                            let mut guard = latest_frame.lock().unwrap();
                            *guard = Some(jpeg_bytes.clone());
                        }

                        // Send to local preview relay server
                        let _ = preview_tx.send(jpeg_bytes.clone());

                        // Try sending to the background decode/virtualcam worker
                        let _ = frame_tx.try_send(jpeg_bytes);

                        buffer.drain(0..actual_end_idx);
                    } else {
                        break;
                    }
                }

                if find_subsequence(&buffer, &[0xFF, 0xD8]).is_none() && buffer.len() > 4096 {
                    buffer.drain(0..buffer.len() - 1);
                }
            }
        }
    }

    drop(frame_tx);
    let _ = worker_handle.await;

    {
        let mut guard = latest_frame.lock().unwrap();
        *guard = None;
    }
    result
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

#[allow(dead_code)]
pub struct FastRgbToNv12 {
    buffer: Vec<u8>,
}

#[allow(dead_code)]
impl FastRgbToNv12 {
    pub fn new(w: usize, h: usize) -> Self {
        let w = w & !1;
        let h = h & !1;
        let y_size = w * h;
        let uv_size = y_size / 2;
        Self {
            buffer: vec![0u8; y_size + uv_size],
        }
    }

    #[inline]
    pub fn convert_strided(&mut self, rgb: &[u8], src_stride: usize, w: usize, h: usize) -> &[u8] {
        let w = w & !1;
        let h = h & !1;
        let y_size = w * h;
        let total_size = y_size + (y_size / 2);
        if self.buffer.len() != total_size {
            self.buffer.resize(total_size, 0);
        }
        if w == 0 || h == 0 || src_stride < w * 3 {
            return &self.buffer;
        }

        let (y_plane, uv_plane) = self.buffer.split_at_mut(y_size);
        let row_pair_size = w * 2;

        for (pair_idx, (y_2rows, uv_row)) in y_plane
            .chunks_exact_mut(row_pair_size)
            .zip(uv_plane.chunks_exact_mut(w))
            .enumerate()
        {
            let row0_offset = pair_idx * 2 * src_stride;
            let row1_offset = row0_offset + src_stride;
            if row1_offset + w * 3 > rgb.len() {
                break;
            }

            let (y_row0, y_row1) = y_2rows.split_at_mut(w);
            let rgb0 = &rgb[row0_offset..row0_offset + w * 3];
            let rgb1 = &rgb[row1_offset..row1_offset + w * 3];

            for x in (0..w).step_by(2) {
                let x3_0 = x * 3;
                let x3_1 = x3_0 + 3;

                let r00 = rgb0[x3_0] as i32;
                let g00 = rgb0[x3_0 + 1] as i32;
                let b00 = rgb0[x3_0 + 2] as i32;

                let r01 = rgb0[x3_1] as i32;
                let g01 = rgb0[x3_1 + 1] as i32;
                let b01 = rgb0[x3_1 + 2] as i32;

                let r10 = rgb1[x3_0] as i32;
                let g10 = rgb1[x3_0 + 1] as i32;
                let b10 = rgb1[x3_0 + 2] as i32;

                let r11 = rgb1[x3_1] as i32;
                let g11 = rgb1[x3_1 + 1] as i32;
                let b11 = rgb1[x3_1 + 2] as i32;

                let y00 = ((66 * r00 + 129 * g00 + 25 * b00 + 128) >> 8) + 16;
                let y01 = ((66 * r01 + 129 * g01 + 25 * b01 + 128) >> 8) + 16;
                let y10 = ((66 * r10 + 129 * g10 + 25 * b10 + 128) >> 8) + 16;
                let y11 = ((66 * r11 + 129 * g11 + 25 * b11 + 128) >> 8) + 16;

                y_row0[x] = y00.clamp(0, 255) as u8;
                y_row0[x + 1] = y01.clamp(0, 255) as u8;
                y_row1[x] = y10.clamp(0, 255) as u8;
                y_row1[x + 1] = y11.clamp(0, 255) as u8;

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

                let u = ((-38 * r_avg - 74 * g_avg + 112 * b_avg + 128) >> 8) + 128;
                let v = ((112 * r_avg - 94 * g_avg - 18 * b_avg + 128) >> 8) + 128;

                uv_row[x] = u.clamp(0, 255) as u8;
                uv_row[x + 1] = v.clamp(0, 255) as u8;
            }
        }
        &self.buffer
    }
}


#[allow(dead_code)]
pub struct FastRgbToYuyv {
    buffer: Vec<u8>,
}

#[allow(dead_code)]
impl FastRgbToYuyv {
    pub fn new(w: usize, h: usize) -> Self {
        let w = w & !1;
        let h = h & !1;
        Self {
            buffer: vec![0u8; w * h * 2],
        }
    }

    #[inline]
    pub fn convert_strided(&mut self, rgb: &[u8], src_stride: usize, w: usize, h: usize) -> &[u8] {
        let w = w & !1;
        let h = h & !1;
        let expected_len = w * h * 2;
        if self.buffer.len() != expected_len {
            self.buffer.resize(expected_len, 0);
        }
        if w == 0 || h == 0 || src_stride < w * 3 {
            return &self.buffer;
        }
        let yuyv = &mut self.buffer;

        for row in 0..h {
            let row_offset = row * src_stride;
            if row_offset + w * 3 > rgb.len() {
                break;
            }
            let rgb_row = &rgb[row_offset..row_offset + w * 3];
            let yuyv_row = &mut yuyv[row * w * 2..(row + 1) * w * 2];

            for pair in 0..(w / 2) {
                let rgb_idx1 = pair * 6;
                let rgb_idx2 = rgb_idx1 + 3;
                let yuyv_idx = pair * 4;

                let r1 = rgb_row[rgb_idx1] as i32;
                let g1 = rgb_row[rgb_idx1 + 1] as i32;
                let b1 = rgb_row[rgb_idx1 + 2] as i32;

                let r2 = rgb_row[rgb_idx2] as i32;
                let g2 = rgb_row[rgb_idx2 + 1] as i32;
                let b2 = rgb_row[rgb_idx2 + 2] as i32;

                let y0 = ((66 * r1 + 129 * g1 + 25 * b1 + 128) >> 8) + 16;
                let y1 = ((66 * r2 + 129 * g2 + 25 * b2 + 128) >> 8) + 16;

                let r_avg = (r1 + r2) >> 1;
                let g_avg = (g1 + g2) >> 1;
                let b_avg = (b1 + b2) >> 1;

                let u = ((-38 * r_avg - 74 * g_avg + 112 * b_avg + 128) >> 8) + 128;
                let v = ((112 * r_avg - 94 * g_avg - 18 * b_avg + 128) >> 8) + 128;

                yuyv_row[yuyv_idx] = y0.clamp(0, 255) as u8;
                yuyv_row[yuyv_idx + 1] = u.clamp(0, 255) as u8;
                yuyv_row[yuyv_idx + 2] = y1.clamp(0, 255) as u8;
                yuyv_row[yuyv_idx + 3] = v.clamp(0, 255) as u8;
            }
        }

        &self.buffer
    }
}

// ---------------------------------------------------------------------------
// Virtual camera driver registration check
// ---------------------------------------------------------------------------

#[allow(dead_code)]
pub fn is_driver_registered() -> bool {
    #[cfg(target_os = "windows")]
    {
        is_windows_driver_registered()
    }
    #[cfg(target_os = "macos")]
    {
        is_macos_driver_registered()
    }
    #[cfg(target_os = "linux")]
    {
        is_linux_driver_registered()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn is_linux_driver_registered() -> bool {
    std::path::Path::new("/dev/video9").exists()
}

#[cfg(target_os = "macos")]
fn is_macos_driver_registered() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn prepare_linux_driver() -> Result<(), String> {
    if !std::path::Path::new("/dev/video9").exists() {
        println!("[camera] /dev/video9 does not exist. Loading v4l2loopback module...");
        let status = create_command("pkexec")
            .args(&["modprobe", "v4l2loopback", "exclusive_caps=1", "card_label=Sync Camera", "video_nr=9"])
            .status()
            .map_err(|e| format!("Failed to run pkexec modprobe: {e}"))?;
        if !status.success() {
            return Err("Failed to load v4l2loopback module".into());
        }
    }

    // Grant device access strictly to the current desktop user (never world-writable 0666).
    let test_open = std::fs::OpenOptions::new().write(true).open("/dev/video9");
    if let Err(ref e) = test_open {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            let uid = nix::unistd::Uid::current().as_raw();
            println!("[camera] Granting /dev/video9 access to UID {uid} via pkexec...");
            let script = format!(
                "chmod 0660 /dev/video9 && (setfacl -m u:{uid}:rw /dev/video9 2>/dev/null || chown {uid} /dev/video9)"
            );
            let acl_status = create_command("pkexec")
                .args(&["sh", "-c", &script])
                .status()
                .map_err(|e| format!("Failed to run pkexec permission grant: {e}"))?;
            if !acl_status.success() {
                return Err("Failed to grant user permissions on /dev/video9".into());
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn is_windows_driver_registered() -> bool {
    let output = create_command("reg")
        .args(&["query", "HKCR\\CLSID\\{A3FCE0F5-3493-419F-958A-ABA1250EC20B}\\InprocServer32", "/ve"])
        .output();

    if let Ok(out) = output {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if line.contains("REG_SZ") {
                    let parts: Vec<&str> = line.split("REG_SZ").collect();
                    if let Some(path_str) = parts.get(1) {
                        let path = path_str.trim().trim_start_matches(r"\\?\");
                        if !path.is_empty() && std::path::Path::new(path).exists() {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn is_windows_driver_renamed() -> bool {
    let output = create_command("reg")
        .args(&[
            "query",
            "HKLM\\SOFTWARE\\Classes\\CLSID\\{860BB310-5D01-11d0-BD3B-00A0C911CE86}\\Instance\\{A3FCE0F5-3493-419F-958A-ABA1250EC20B}",
            "/v",
            "FriendlyName",
        ])
        .output();

    if let Ok(out) = output {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            return stdout.contains("Sync Camera");
        }
    }
    false
}

#[cfg(target_os = "windows")]
pub fn prepare_windows_driver(app: &tauri::AppHandle) -> Result<(), String> {
    if is_windows_driver_registered() {
        println!("[camera] Virtual camera driver is registered and verified on disk. Ready for streaming.");
        return Ok(());
    }

    use tauri::path::BaseDirectory;
    let mut dll_path = app
        .path()
        .resolve("obs-virtualcam-module64.dll", BaseDirectory::Resource)
        .ok()
        .filter(|p| p.exists())
        .or_else(|| {
            app.path()
                .resolve("resources/obs-virtualcam-module64.dll", BaseDirectory::Resource)
                .ok()
                .filter(|p| p.exists())
        });

    #[cfg(debug_assertions)]
    if dll_path.is_none() {
        let dev_path = std::path::PathBuf::from("src-tauri/resources/obs-virtualcam-module64.dll");
        if dev_path.exists() {
            dll_path = Some(dev_path);
        } else {
            let res_path = std::path::PathBuf::from("resources/obs-virtualcam-module64.dll");
            if res_path.exists() {
                dll_path = Some(res_path);
            }
        }
    }

    let dll_path = match dll_path {
        Some(p) if p.exists() => {
            let canonical = std::fs::canonicalize(&p).unwrap_or(p);
            #[cfg(not(debug_assertions))]
            {
                if let Ok(res_dir) = app.path().resource_dir() {
                    let canon_res = std::fs::canonicalize(&res_dir).unwrap_or(res_dir);
                    if !canonical.starts_with(&canon_res) {
                        return Err("Refusing to register virtual camera DLL outside application resource directory.".into());
                    }
                }
            }
            let path_str = canonical.to_string_lossy().to_string();
            let clean_path = path_str.trim_start_matches(r"\\?\").to_string();
            std::path::PathBuf::from(clean_path)
        }
        _ => {
            return Err("Bundled virtual camera module obs-virtualcam-module64.dll not found.".into());
        }
    };

    println!("[camera] Registering virtual camera driver at {:?} with elevated prompt...", dll_path);

    // Single-quoted PowerShell literal prevents `$()`, backtick, or quote expansion.
    let ps_script = format!(
        "& regsvr32.exe /s '{}'; \
         Set-ItemProperty -Path 'HKLM:\\SOFTWARE\\Classes\\CLSID\\{{860BB310-5D01-11d0-BD3B-00A0C911CE86}}\\Instance\\{{A3FCE0F5-3493-419F-958A-ABA1250EC20B}}' -Name 'FriendlyName' -Value 'Sync Camera' -Force -ErrorAction SilentlyContinue; \
         Set-ItemProperty -Path 'HKLM:\\SOFTWARE\\Classes\\CLSID\\{{A3FCE0F5-3493-419F-958A-ABA1250EC20B}}' -Name '(Default)' -Value 'Sync Camera' -Force -ErrorAction SilentlyContinue",
        dll_path.to_string_lossy().replace('\'', "''")
    );

    let utf16_bytes: Vec<u8> = ps_script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let encoded_cmd = STANDARD.encode(&utf16_bytes);

    let status = create_command("powershell")
        .args(&[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("Start-Process powershell -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', '{}' -Verb RunAs -Wait", encoded_cmd),
        ])
        .status()
        .map_err(|e| format!("Failed to launch elevated registration: {e}"))?;

    if !status.success() {
        return Err("Registration failed or was cancelled by the user.".into());
    }

    if !is_windows_driver_registered() {
        return Err("DLL registration command completed, but virtual camera driver is not registered. Please ensure Administrator permission was granted.".into());
    }

    println!("[camera] Virtual camera driver registered successfully!");
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux_cam {
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use super::create_command;

    pub struct LinuxVirtualCamera(File);

    impl LinuxVirtualCamera {
        pub fn create(w: u32, h: u32) -> Result<Self, String> {
            // Set the video format on the device BEFORE opening the file writer.
            // Setting format fails with EBUSY if a writer is already holding the device descriptor.
            let format_status = create_command("v4l2-ctl")
                .args(&[
                    "-d", "/dev/video9",
                    "--set-fmt-video-out",
                    &format!("width={},height={},pixelformat=YUYV", w, h)
                ])
                .status()
                .map_err(|e| format!("Failed to run v4l2-ctl: {e}"))?;

            if !format_status.success() {
                eprintln!("[camera] Warning: v4l2-ctl returned non-zero status");
            }

            // Open the file descriptor to write MJPEG/YUYV frames.
            let file = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(0x800) // O_NONBLOCK (2048) on Linux
                .open("/dev/video9")
                .map_err(|e| format!("Failed to open /dev/video9 for writing: {e}"))?;

            Ok(LinuxVirtualCamera(file))
        }

        pub fn send(&mut self, yuyv: &[u8]) -> Result<(), String> {
            match self.0.write_all(yuyv) {
                Ok(_) => {
                    let _ = self.0.flush();
                    Ok(())
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // Consumer is slow, drop the frame to prevent freezing
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod win_cam {
    use virtualcam::{Camera, PixelFormat};

    pub struct WinVirtualCamera(Camera);

    impl WinVirtualCamera {
        pub fn create(w: u32, h: u32) -> Result<Self, String> {
            let cam = Camera::builder(w, h, 30.0)
                .format(PixelFormat::NV12)
                .build()
                .map_err(|e| format!("Failed to create Windows virtual camera: {e}"))?;
            Ok(WinVirtualCamera(cam))
        }

        pub fn send(&mut self, nv12: &[u8]) -> Result<(), String> {
            self.0.send(nv12).map_err(|e| e.to_string())
        }
    }
}

#[tauri::command]
pub async fn get_latest_frame(
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let guard = state.latest_camera_frame.lock().unwrap();
    if let Some(ref bytes) = *guard {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        Ok(Some(STANDARD.encode(bytes)))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_auth_requires_exact_token_and_safe_origin() {
        let tok = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcdefg";
        assert!(verify_preview_http_head(
            &format!("GET /{tok}?t=1700000 HTTP/1.1\r\nHost: 127.0.0.1:41234\r\n\r\n"),
            tok
        ));
        assert!(verify_preview_http_head(
            &format!("GET /{tok} HTTP/1.1\r\nOrigin: tauri://localhost\r\n\r\n"),
            tok
        ));
        assert!(!verify_preview_http_head(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:41234\r\n\r\n",
            tok
        ));
        assert!(!verify_preview_http_head(
            "GET /wrong-token HTTP/1.1\r\nHost: 127.0.0.1:41234\r\n\r\n",
            tok
        ));
        assert!(!verify_preview_http_head(
            &format!("GET /{tok} HTTP/1.1\r\nOrigin: https://evil.example\r\n\r\n"),
            tok
        ));
    }

    #[test]
    fn converters_never_panic_on_odd_dimensions_or_short_grayscale_buffers() {
        let mut yuyv = FastRgbToYuyv::new(0, 0);
        let mut nv12 = FastRgbToNv12::new(0, 0);

        // Odd dimensions (641x481) with full RGB stride
        let src_w = 641usize;
        let src_h = 481usize;
        let rgb = vec![128u8; src_w * src_h * 3];
        let out_yuyv = yuyv.convert_strided(&rgb, src_w * 3, src_w, src_h);
        assert_eq!(out_yuyv.len(), 640 * 480 * 2);
        let out_nv12 = nv12.convert_strided(&rgb, src_w * 3, src_w, src_h);
        assert_eq!(out_nv12.len(), 640 * 480 * 3 / 2);

        // Short / malformed buffer (e.g. grayscale length w*h instead of w*h*3) must not panic
        let short_buf = vec![64u8; 640 * 480];
        let _ = yuyv.convert_strided(&short_buf, 640 * 3, 640, 480);
        let _ = nv12.convert_strided(&short_buf, 640 * 3, 640, 480);
    }
}

