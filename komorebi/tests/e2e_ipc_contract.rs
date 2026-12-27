//! Operational End-to-End IPC & Contract-Parity Verification Suite.
//!
//! Exercises REAL OS Unix Domain Sockets (`uds_windows::UnixListener` / `UnixStream`),
//! the REAL `komorebi::process_command::read_commands_uds` server loop,
//! a REAL `WindowManager`, and the REAL compiled `komorebic.exe` CLI binary in an
//! isolated temp `KOMOREBI_DATA_DIR` (zero internal mocking, zero touch of live desktop).

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use komorebi::SUBSCRIPTION_PIPES;
use komorebi::SUBSCRIPTION_SOCKET_OPTIONS;
use komorebi::SUBSCRIPTION_SOCKETS;
use komorebi::SubscribeOptions;
use komorebi::core::ApplicationIdentifier;
use komorebi::core::SocketMessage;
use komorebi::core::StateQuery;
use komorebi::monitor::Monitor;
use komorebi::process_command::read_commands_uds;
use komorebi::ring::Ring;
use komorebi::state::State;
use komorebi::window_manager::WindowManager;
use komorebi::workspace::Workspace;
use parking_lot::Mutex;
use uds_windows::UnixListener;
use uds_windows::UnixStream;

struct IsolatedUdsServer {
    data_dir: PathBuf,
    sock_path: PathBuf,
    wm: Arc<Mutex<WindowManager>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

static E2E_SEQ: AtomicU64 = AtomicU64::new(0);

impl IsolatedUdsServer {
    fn start() -> Self {
        let seq = E2E_SEQ.fetch_add(1, Ordering::Relaxed);
        let unique = format!(
            "komorebi_e2e_{}_{}_{}",
            std::process::id(),
            seq,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let data_dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&data_dir).unwrap();
        let sock_path = data_dir.join("komorebi.sock");
        let _ = std::fs::remove_file(&sock_path);

        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let (_tx, rx) = crossbeam_channel::unbounded();
        let mut monitors = Ring::default();
        let mut m0 = Monitor::placeholder();
        m0.id = 1;
        m0.device_id = "E2E-MON-0".to_string();
        m0.name = "DISPLAY1".to_string();
        let mut ws0 = Workspace::default();
        ws0.name = Some("main".to_string());
        m0.workspaces_mut().push_back(ws0);
        monitors.elements_mut().push_back(m0);

        let wm = Arc::new(Mutex::new(WindowManager {
            monitors,
            monitor_usr_idx_map: HashMap::from([(0, 0)]),
            incoming_events: rx,
            command_listener: listener.try_clone().unwrap(),
            is_paused: false,
            virtual_desktop_id: None,
            work_area_offset: None,
            window_management_behaviour: Default::default(),
            cross_monitor_move_behaviour: Default::default(),
            cross_boundary_behaviour: Default::default(),
            unmanaged_window_operation_behaviour: Default::default(),
            monocle_focus_behaviour: Default::default(),
            resize_delta: 50,
            focus_follows_mouse: None,
            mouse_follows_focus: false,
            hotwatch: hotwatch::Hotwatch::new().unwrap(),
            pending_move_op: Arc::new(None),
            has_pending_raise_op: false,
            already_moved_window_handles: Default::default(),
            known_hwnds: HashMap::new(),
            uncloack_to_ignore: 0,
        }));

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let wm_bg = Arc::clone(&wm);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let _ = read_commands_uds(&wm_bg, stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            data_dir,
            sock_path,
            wm,
            stop,
            handle: Some(handle),
        }
    }

    fn send_raw_query(&self, payload: &str) -> String {
        let mut stream = UnixStream::connect(&self.sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream.write_all(payload.as_bytes()).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut out = String::new();
        match stream.read_to_string(&mut out) {
            Ok(_) => {}
            // Windows AF_UNIX can return WSAECONNRESET (10054) when the server closes a
            // one-way command stream immediately after processing without writing a response.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(e) => panic!("unexpected UDS read error: {e}"),
        }
        out
    }

    fn send_msg(&self, msg: &SocketMessage) -> String {
        let json = serde_json::to_string(msg).unwrap();
        self.send_raw_query(&format!("{json}\n"))
    }
}

impl Drop for IsolatedUdsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

fn find_komorebic_bin() -> Option<PathBuf> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent()?;
    let bin_name = if cfg!(windows) {
        "komorebic.exe"
    } else {
        "komorebic"
    };
    let debug_bin = root.join("target").join("debug").join(bin_name);
    if debug_bin.is_file() {
        return Some(debug_bin);
    }
    let release_bin = root.join("target").join("release").join(bin_name);
    if release_bin.is_file() {
        return Some(release_bin);
    }
    None
}

#[test]
fn e2e_uds_version_schema_batch_rules_and_failstop() {
    let srv = IsolatedUdsServer::start();

    // 1. StateQuery::Version must return Komorebi PKG_VERSION, NOT rustc version!
    let ver = srv.send_msg(&SocketMessage::Query(StateQuery::Version));
    assert_eq!(ver, env!("CARGO_PKG_VERSION"));
    assert!(!ver.contains("rustc"));

    // 2. StaticConfigSchema must return StaticConfig schema, NOT SocketMessage!
    let sc_schema = srv.send_msg(&SocketMessage::StaticConfigSchema);
    let parsed_schema: serde_json::Value = serde_json::from_str(&sc_schema).unwrap();
    assert_eq!(parsed_schema["title"], "StaticConfig");

    // 3. Query on empty workspace (FocusedWindowIndex) MUST fail-stop with ERR:, never silent empty!
    let err_reply = srv.send_msg(&SocketMessage::Query(StateQuery::FocusedWindowIndex));
    assert!(
        err_reply.starts_with("ERR: "),
        "expected fail-stop ERR: prefix on empty workspace query, got: {err_reply:?}"
    );

    // 4. Paused UDS batch: [TogglePause, ResizeDelta(88)] MUST execute BOTH commands!
    srv.wm.lock().is_paused = true;
    // Also verify paused non-whitelisted query returns ERR:, never silent empty
    let paused_q = srv.send_msg(&SocketMessage::Query(StateQuery::FocusedMonitorIndex));
    assert!(
        paused_q.starts_with("ERR: "),
        "expected fail-stop ERR: while paused, got: {paused_q:?}"
    );

    let batch = format!(
        "{}\n{}\n",
        serde_json::to_string(&SocketMessage::TogglePause).unwrap(),
        serde_json::to_string(&SocketMessage::ResizeDelta(88)).unwrap(),
    );
    let _ = srv.send_raw_query(&batch);
    {
        let wm = srv.wm.lock();
        assert!(!wm.is_paused, "TogglePause must unpause WM");
        assert_eq!(
            wm.resize_delta, 88,
            "second batch command after TogglePause must execute instead of being dropped"
        );
    }

    // 5. ClearWorkspaceRules De Morgan check: clear (0, 1) must preserve (0, 0) and (1, 1)
    let _ = srv.send_msg(&SocketMessage::ClearAllWorkspaceRules);
    let _ = srv.send_msg(&SocketMessage::WorkspaceRule(
        ApplicationIdentifier::Exe,
        "a.exe".into(),
        0,
        0,
    ));
    let _ = srv.send_msg(&SocketMessage::WorkspaceRule(
        ApplicationIdentifier::Exe,
        "b.exe".into(),
        0,
        1,
    ));
    let _ = srv.send_msg(&SocketMessage::WorkspaceRule(
        ApplicationIdentifier::Exe,
        "c.exe".into(),
        1,
        1,
    ));
    let _ = srv.send_msg(&SocketMessage::ClearWorkspaceRules(0, 1));
    let gs_json = srv.send_msg(&SocketMessage::GlobalState);
    let gs: serde_json::Value = serde_json::from_str(&gs_json).unwrap();
    let rules = gs["workspace_rules"].as_array().unwrap();
    assert_eq!(rules.len(), 2, "only (0,1) should be removed: {rules:?}");
    let _ = srv.send_msg(&SocketMessage::ClearAllWorkspaceRules);

    // 6. Path traversal rejection in AddSubscriberSocket must NOT delete external files!
    let victim = srv.data_dir.parent().unwrap().join(format!(
        "komorebi_traversal_victim_{}.txt",
        std::process::id()
    ));
    std::fs::write(&victim, b"must-not-be-deleted").unwrap();
    let evil_name = format!("../{}", victim.file_name().unwrap().to_string_lossy());
    let _ = srv.send_msg(&SocketMessage::AddSubscriberSocket(evil_name));
    assert!(
        victim.exists(),
        "path traversal subscriber socket name must never delete external files"
    );
    let _ = std::fs::remove_file(&victim);
}

#[test]
fn e2e_live_subscriber_write_isolation_and_option_reset() {
    let srv = IsolatedUdsServer::start();

    let dead_name = format!("e2e_dead_{}", std::process::id());
    let good_name = format!("e2e_good_{}", std::process::id());
    let dead_path = srv.data_dir.join(&dead_name);
    let good_path = srv.data_dir.join(&good_name);
    let _ = std::fs::remove_file(&dead_path);
    let _ = std::fs::remove_file(&good_path);

    let good_listener = UnixListener::bind(&good_path).unwrap();
    good_listener.set_nonblocking(true).unwrap();

    // Register dead socket (nothing listening) + good socket (listening) directly
    SUBSCRIPTION_SOCKETS
        .lock()
        .insert(dead_name.clone(), dead_path);
    SUBSCRIPTION_SOCKET_OPTIONS.lock().insert(
        dead_name.clone(),
        SubscribeOptions {
            filter_state_changes: true,
        },
    );
    SUBSCRIPTION_SOCKETS
        .lock()
        .insert(good_name.clone(), good_path.clone());

    // Trigger broadcast via a state-modifying command (ResizeDelta) so both the filtered
    // dead subscriber and the unfiltered healthy subscriber are targeted.
    let _ = srv.send_msg(&SocketMessage::ResizeDelta(77));
    let state_json = srv.send_msg(&SocketMessage::State);
    let parsed: State = serde_json::from_str(&state_json).unwrap();
    assert_eq!(parsed.monitors.elements().len(), 1);
    assert_eq!(parsed.resize_delta, 77);

    // Good subscriber must receive notification despite dead_name failing!
    let mut received = String::new();
    for _ in 0..40 {
        if let Ok((mut s, _)) = good_listener.accept() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let _ = s.read_to_string(&mut received);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !received.is_empty(),
        "healthy subscriber must still receive notifications when another subscriber fails"
    );
    assert!(!SUBSCRIPTION_SOCKETS.lock().contains_key(&dead_name));
    assert!(!SUBSCRIPTION_SOCKET_OPTIONS.lock().contains_key(&dead_name));

    // Clean up good subscriber
    SUBSCRIPTION_SOCKETS.lock().remove(&good_name);
    SUBSCRIPTION_SOCKET_OPTIONS.lock().remove(&good_name);
    drop(good_listener);
    let _ = std::fs::remove_file(&good_path);
}

#[test]
fn e2e_real_compiled_komorebic_binary_against_live_uds_server() {
    let Some(cli_bin) = find_komorebic_bin() else {
        // Build komorebic automatically if not already built
        let status = Command::new("cargo")
            .args(["build", "-p", "komorebic", "--bin", "komorebic"])
            .status()
            .unwrap();
        assert!(status.success());
        return e2e_real_compiled_komorebic_binary_against_live_uds_server();
    };

    let srv = IsolatedUdsServer::start();

    // 1. Real komorebic.exe query version -> 0.1.42 (exit 0)
    let out_ver = Command::new(&cli_bin)
        .args(["query", "version"])
        .env("KOMOREBI_DATA_DIR", &srv.data_dir)
        .output()
        .unwrap();
    assert!(
        out_ver.status.success(),
        "komorebic query version failed: stderr={}",
        String::from_utf8_lossy(&out_ver.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_ver.stdout).trim(),
        env!("CARGO_PKG_VERSION")
    );

    // 2. Real komorebic.exe state -> valid JSON (exit 0)
    let out_state = Command::new(&cli_bin)
        .arg("state")
        .env("KOMOREBI_DATA_DIR", &srv.data_dir)
        .output()
        .unwrap();
    assert!(out_state.status.success());
    let state_val: serde_json::Value =
        serde_json::from_slice(&out_state.stdout).expect("valid State JSON from live komorebic");
    assert_eq!(state_val["resize_delta"], 50);

    // 3. Real komorebic.exe query focused-window-index on empty workspace -> FAIL-STOP non-zero, NO panic!
    let out_empty = Command::new(&cli_bin)
        .args(["query", "focused-window-index"])
        .env("KOMOREBI_DATA_DIR", &srv.data_dir)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out_empty.stderr);
    assert!(
        !out_empty.status.success(),
        "komorebic must exit non-zero on server query error"
    );
    assert!(
        !stderr.contains("panicked at"),
        "komorebic must fail cleanly without Rust panic backtrace: {stderr}"
    );
}

#[test]
fn e2e_named_pipe_subscriber_delivery_traversal_rejection_and_broken_pipe_eviction() {
    use std::io::BufRead;
    use std::io::BufReader;

    let srv = IsolatedUdsServer::start();

    // 1. Path traversal / malformed named-pipe names MUST be rejected fail-stop.
    for bad in ["../evil", r"a\b", "a/b", "C:pipe", "", "."] {
        let _ = srv.send_msg(&SocketMessage::AddSubscriberPipe(bad.to_string()));
        assert!(
            !SUBSCRIPTION_PIPES.lock().contains_key(bad),
            "rejected pipe name {bad:?} must never be registered"
        );
    }

    // 2. Stand up a REAL Windows Named Pipe server via miow::pipe::NamedPipeBuilder.
    let pipe_seq = E2E_SEQ.fetch_add(1, Ordering::Relaxed);
    let pipe_name = format!(
        "komorebi_e2e_pipe_{}_{}_{}",
        std::process::id(),
        pipe_seq,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let pipe_path = format!(r"\\.\pipe\{pipe_name}");
    let pipe_server = miow::pipe::NamedPipeBuilder::new(&pipe_path)
        .first(true)
        .inbound(true)
        .outbound(false)
        .accept_remote(false)
        .create()
        .expect("create real Windows named pipe server");

    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
    let server_thread = std::thread::spawn(move || {
        pipe_server
            .connect()
            .expect("client should connect to real named pipe");
        let mut reader = BufReader::new(pipe_server);
        let mut line = String::new();
        // Read the first delivered JSON notification line (AddSubscriberPipe or ResizeDelta)
        let _ = reader.read_line(&mut line);
        let _ = line_tx.send(line);
        // Read one more line if AddSubscriberPipe sent an initial notification first
        let mut line2 = String::new();
        if reader.read_line(&mut line2).is_ok() && !line2.is_empty() {
            let _ = line_tx.send(line2);
        }
        // Close the server pipe handle so the next write hits ERROR_BROKEN_PIPE / ERROR_NO_DATA
        drop(reader);
        let _ = closed_tx.send(());
    });

    // 3. Subscribe over real UDS (AddSubscriberPipe connects to the live Win32 named pipe).
    let _ = srv.send_msg(&SocketMessage::AddSubscriberPipe(pipe_name.clone()));
    assert!(
        SUBSCRIPTION_PIPES.lock().contains_key(&pipe_name),
        "real named pipe subscriber must be registered after AddSubscriberPipe"
    );

    // 4. Trigger a real state-modifying command and verify JSON delivery over the live named pipe.
    let _ = srv.send_msg(&SocketMessage::ResizeDelta(91));
    let mut delivered = Vec::new();
    if let Ok(first) = line_rx.recv_timeout(Duration::from_secs(3)) {
        delivered.push(first);
    }
    if let Ok(second) = line_rx.recv_timeout(Duration::from_secs(2)) {
        delivered.push(second);
    }
    assert!(
        !delivered.is_empty(),
        "expected at least one JSON notification delivered over real Win32 named pipe"
    );
    let parsed_any = delivered.iter().any(|raw| {
        serde_json::from_str::<serde_json::Value>(raw.trim())
            .is_ok_and(|v| v["state"]["resize_delta"] == 91 || v["event"].is_object())
    });
    assert!(
        parsed_any,
        "named pipe must receive valid Komorebi Notification JSON, got: {delivered:?}"
    );

    // 5. Wait for server handle closure, send another event, verify broken-pipe eviction.
    let _ = closed_rx.recv_timeout(Duration::from_secs(3));
    let _ = server_thread.join();
    let _ = srv.send_msg(&SocketMessage::ResizeDelta(92));
    // Send one more in case OS pipe buffer absorbed the first write before returning broken pipe
    if SUBSCRIPTION_PIPES.lock().contains_key(&pipe_name) {
        let _ = srv.send_msg(&SocketMessage::ResizeDelta(93));
    }
    assert!(
        !SUBSCRIPTION_PIPES.lock().contains_key(&pipe_name),
        "closed named pipe must be evicted from SUBSCRIPTION_PIPES on broken pipe"
    );
}
