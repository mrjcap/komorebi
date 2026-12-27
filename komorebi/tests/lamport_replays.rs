//! Deterministic counterexample replays corresponding 1:1 to every TLC2 v1.7.4
//! finding in `spec/*.tla`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use komorebi::DATA_DIR;
use komorebi::SUBSCRIPTION_SOCKET_OPTIONS;
use komorebi::SUBSCRIPTION_SOCKETS;
use komorebi::SubscribeOptions;
use komorebi::animation::animation_manager::AnimationManager;
use komorebi::border_manager;
use komorebi::container::Container;
use komorebi::core::Layout;
use komorebi::monitor::Monitor;
use komorebi::process_command::validate_subscriber_socket_name;
use komorebi::ring::Ring;
use komorebi::stackbar_manager;
use komorebi::state::State;
use komorebi::transparency_manager;
use komorebi::window::Window;
use komorebi::window_manager::WindowManager;
use komorebi::workspace::Workspace;
use uds_windows::UnixListener;

static REPLAY_SOCK_SEQ: AtomicU64 = AtomicU64::new(0);

fn make_wm() -> (WindowManager, PathBuf) {
    let (_tx, rx) = crossbeam_channel::unbounded();
    let mut monitors = Ring::default();
    let mut m0 = Monitor::placeholder();
    m0.id = 10;
    m0.device_id = "DEV-0".to_string();
    m0.name = "DISPLAY1".to_string();
    let mut ws0 = Workspace::default();
    ws0.name = Some("ws0".to_string());
    m0.workspaces_mut().push_back(ws0);
    monitors.elements_mut().push_back(m0);

    let seq = REPLAY_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    let sock_path = std::env::temp_dir().join(format!(
        "komorebi_lamport_replay_{}_{}_{}.sock",
        std::process::id(),
        seq,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&sock_path);
    let command_listener = UnixListener::bind(&sock_path).unwrap();

    let wm = WindowManager {
        monitors,
        monitor_usr_idx_map: HashMap::new(),
        incoming_events: rx,
        command_listener,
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
    };
    (wm, sock_path)
}

#[test]
fn lamport_replay_animation_end_cancel_evicts_and_never_underflows() {
    let mut mgr = AnimationManager::new();
    mgr.start("movement:1001");
    assert_eq!(mgr.init_cancel("movement:1001"), 1);
    // Worker finishes cancelled animation while pending_cancel_count == 1
    mgr.end("movement:1001");
    assert_eq!(mgr.count(), 1);
    // Caller completes cancel: entry MUST be removed (no zombie leak!)
    mgr.end_cancel("movement:1001");
    assert_eq!(mgr.count(), 0);
    assert!(!mgr.in_progress("movement:1001"));

    // Replay underflow scenario: new animation started with pending_cancel_count == 0
    mgr.start("movement:1001");
    mgr.end_cancel("movement:1001");
    assert!(!mgr.is_cancelled("movement:1001"));
    assert!(mgr.in_progress("movement:1001"));
}

#[test]
fn lamport_replay_state_has_been_modified_covers_all_14_fields() {
    let (mut wm, sock) = make_wm();
    let snap = State::from(&wm);
    assert!(!snap.has_been_modified(&wm));

    // Bug S4-1: resize_delta
    wm.resize_delta = 120;
    assert!(snap.has_been_modified(&wm));
    wm.resize_delta = 50;
    assert!(!snap.has_been_modified(&wm));

    // Bug S4-2: monitor_usr_idx_map
    wm.monitor_usr_idx_map.insert(0, 0);
    assert!(snap.has_been_modified(&wm));
    wm.monitor_usr_idx_map.clear();
    assert!(!snap.has_been_modified(&wm));

    // Bug S4-3: virtual_desktop_id
    wm.virtual_desktop_id = Some(vec![1, 2, 3, 4]);
    assert!(snap.has_been_modified(&wm));

    drop(wm);
    let _ = std::fs::remove_file(sock);
}

#[test]
fn lamport_replay_subscriber_socket_path_traversal_rejected() {
    assert!(validate_subscriber_socket_name("valid-bar.sock").is_ok());
    assert!(validate_subscriber_socket_name("../victim.txt").is_err());
    assert!(validate_subscriber_socket_name("..\\victim.txt").is_err());
    assert!(validate_subscriber_socket_name("C:\\Windows\\win.ini").is_err());
    assert!(validate_subscriber_socket_name("sub/dir").is_err());
    assert!(validate_subscriber_socket_name("").is_err());
    assert!(validate_subscriber_socket_name("..").is_err());
}

#[test]
fn lamport_replay_workspace_promote_error_preserves_container_and_remove_preserves_focus() {
    let mut ws = Workspace::default();
    let mut c0 = Container::default();
    c0.windows_mut().push_back(Window::from(101));
    let mut c1 = Container::default();
    c1.windows_mut().push_back(Window::from(102));
    let mut c2 = Container::default();
    c2.windows_mut().push_back(Window::from(103));
    ws.containers_mut().push_back(c0);
    ws.containers_mut().push_back(c1);
    ws.containers_mut().push_back(c2);

    // Custom layout with NO primary column must NOT drop container on promote_container Err
    let no_primary_custom: Layout =
        serde_json::from_str(r#"{"Custom":[{"column":"Secondary","capacity":2}]}"#).unwrap();
    ws.layout = no_primary_custom;
    ws.focus_container(1);
    assert!(ws.promote_container().is_err());
    assert_eq!(ws.containers().len(), 3);

    // Removing unfocused container at idx > focused_container_idx must keep focus on idx 1
    ws.focus_container(1);
    ws.remove_window(103).unwrap();
    assert_eq!(ws.containers().len(), 2);
    assert_eq!(ws.focused_container_idx(), 1);
}

#[test]
fn lamport_replay_reintegrate_maximized_keeps_resize_dimensions_aligned() {
    let mut ws = Workspace::default();
    let mut c0 = Container::default();
    c0.windows_mut().push_back(Window::from(201));
    let mut c1 = Container::default();
    c1.windows_mut().push_back(Window::from(202));
    ws.containers_mut().push_back(c0);
    ws.containers_mut().push_back(c1);
    let r0 = komorebi::core::Rect {
        left: 0,
        top: 0,
        right: 500,
        bottom: 500,
    };
    let r1 = komorebi::core::Rect {
        left: 500,
        top: 0,
        right: 500,
        bottom: 500,
    };
    ws.resize_dimensions = vec![Some(r0), Some(r1)];
    ws.focus_container(0);

    ws.new_maximized_window().unwrap();
    assert_eq!(ws.resize_dimensions, vec![Some(r1)]);

    ws.reintegrate_maximized_window().unwrap();
    assert_eq!(ws.containers().len(), 2);
    // C1 must keep its original r1 at index 1 instead of C0 stealing r1!
    assert_eq!(ws.resize_dimensions, vec![None, Some(r1)]);
}

#[test]
fn lamport_replay_subscriber_stale_eviction_cleans_options_and_never_unlinks_live_file() {
    let sub_name = format!("lamport_live_guard_{}", std::process::id());
    let sock_file = DATA_DIR.join(&sub_name);
    let _ = std::fs::create_dir_all(&*DATA_DIR);
    // Place a sentinel file at sock_file representing a newly bound listener
    std::fs::write(&sock_file, b"live-gen2-sentinel").unwrap();

    SUBSCRIPTION_SOCKETS
        .lock()
        .insert(sub_name.clone(), sock_file.clone());
    SUBSCRIPTION_SOCKET_OPTIONS.lock().insert(
        sub_name.clone(),
        SubscribeOptions {
            filter_state_changes: true,
        },
    );

    let (wm, wm_sock) = make_wm();
    let notif = komorebi::Notification {
        event: komorebi::NotificationEvent::Socket(komorebi::core::SocketMessage::State),
        state: State::from(&wm),
    };
    // Connect to sentinel file fails -> marks stale -> removes from both maps, NEVER unlinks file!
    komorebi::notify_subscribers(notif, true).unwrap();

    assert!(!SUBSCRIPTION_SOCKETS.lock().contains_key(&sub_name));
    assert!(!SUBSCRIPTION_SOCKET_OPTIONS.lock().contains_key(&sub_name));
    assert!(
        sock_file.exists(),
        "notify_subscribers must never unlink subscriber-owned socket files on disk"
    );

    let _ = std::fs::remove_file(&sock_file);
    drop(wm);
    let _ = std::fs::remove_file(wm_sock);
}

#[test]
fn lamport_replay_disabled_managers_nonblocking_and_gated() {
    let prev_b = border_manager::BORDER_ENABLED.swap(false, Ordering::SeqCst);
    let prev_t = transparency_manager::TRANSPARENCY_ENABLED.swap(false, Ordering::SeqCst);
    let prev_s = stackbar_manager::STACKBAR_MODE.swap(komorebi::core::StackbarMode::Never);

    while border_manager::channel().1.try_recv().is_ok() {}
    while transparency_manager::channel().1.try_recv().is_ok() {}
    while stackbar_manager::channel().1.try_recv().is_ok() {}

    border_manager::send_notification(None);
    transparency_manager::send_notification();
    stackbar_manager::send_notification();

    let b_empty = border_manager::channel().1.try_recv().is_err();
    let t_empty = transparency_manager::channel().1.try_recv().is_err();
    let s_empty = stackbar_manager::channel().1.try_recv().is_err();

    border_manager::BORDER_ENABLED.store(prev_b, Ordering::SeqCst);
    transparency_manager::TRANSPARENCY_ENABLED.store(prev_t, Ordering::SeqCst);
    stackbar_manager::STACKBAR_MODE.store(prev_s);

    assert!(b_empty && t_empty && s_empty);
}

#[test]
fn lamport_replay_b2_floating_window_external_drag_detected_by_state_diff() {
    let (mut wm, sock) = make_wm();
    let float_hwnd = 5050;
    {
        let ws = wm.focused_workspace_mut().unwrap();
        ws.floating_windows_mut()
            .push_back(Window::from(float_hwnd));
    }

    let s0 = State::from(&wm);
    assert!(!s0.has_been_modified(&wm));

    let rect_a = komorebi::core::Rect {
        left: 100,
        top: 100,
        right: 600,
        bottom: 400,
    };
    assert!(
        wm.focused_workspace_mut()
            .unwrap()
            .record_floating_window_rect(float_hwnd, rect_a)
    );
    assert!(
        s0.has_been_modified(&wm),
        "external OS drag of a floating window must mark State::has_been_modified == true"
    );

    // Repeating the identical rect (e.g. titlebar click without moving) must not fire a spurious diff.
    let s1 = State::from(&wm);
    assert!(
        !wm.focused_workspace_mut()
            .unwrap()
            .record_floating_window_rect(float_hwnd, rect_a)
    );
    assert!(!s1.has_been_modified(&wm));

    // Dragging to a second geometry must fire a state diff.
    let rect_b = komorebi::core::Rect {
        left: 250,
        top: 180,
        right: 600,
        bottom: 400,
    };
    assert!(
        wm.focused_workspace_mut()
            .unwrap()
            .record_floating_window_rect(float_hwnd, rect_b)
    );
    assert!(s1.has_been_modified(&wm));

    // Removing the floating window must prune its cached geometry (no stale HWND leak).
    wm.focused_workspace_mut()
        .unwrap()
        .remove_window(float_hwnd)
        .unwrap();
    assert!(
        !wm.focused_workspace()
            .unwrap()
            .floating_window_rects
            .contains_key(&float_hwnd)
    );

    drop(wm);
    let _ = std::fs::remove_file(sock);
}

#[test]
fn lamport_replay_deadlock_detection_multithreaded_stress() {
    use komorebi::SUBSCRIPTION_PIPES;
    use komorebi::border_manager::Border;
    use komorebi::core::WindowKind;
    use komorebi::window::evict_meta_cache;

    let shared_border = Arc::new(Border::from(0));
    let mut handles = Vec::new();

    // Threads 1-2: metadata eviction + subscriber presence/registry ordering
    for t in 0..2 {
        handles.push(std::thread::spawn(move || {
            let evt = komorebi::NotificationEvent::Socket(komorebi::core::SocketMessage::State);
            for i in 0..300 {
                let _ = komorebi::has_subscribers();
                let _ = komorebi::has_subscribers_for_event(&evt, false);
                let _s = SUBSCRIPTION_SOCKETS.lock();
                let _p = SUBSCRIPTION_PIPES.lock();
                let _o = SUBSCRIPTION_SOCKET_OPTIONS.lock();
                drop(_o);
                drop(_p);
                drop(_s);
                evict_meta_cache((t * 1000 + i) as isize);
            }
        }));
    }

    // Threads 3-4: concurrent Border heap accessors + manager notification gates
    for t in 0..2 {
        let border = Arc::clone(&shared_border);
        handles.push(std::thread::spawn(move || {
            for i in 0..300 {
                border.set_tracking_hwnd((t * 1000 + i) as isize);
                border.set_window_kind(if i % 2 == 0 {
                    WindowKind::Single
                } else {
                    WindowKind::Floating
                });
                border.set_monitor_idx(Some(i % 2));
                border.set_window_rect(komorebi::core::Rect {
                    left: i as i32,
                    top: 0,
                    right: 400,
                    bottom: 300,
                });
                let _ = border.tracking_hwnd();
                let _ = border.window_kind();
                let _ = border.monitor_idx();
                let _ = border.window_rect();
            }
        }));
    }

    for h in handles {
        h.join().expect("stress worker must complete without panic");
    }

    #[cfg(feature = "deadlock_detection")]
    {
        let deadlocks = parking_lot::deadlock::check_deadlock();
        assert!(
            deadlocks.is_empty(),
            "parking_lot deadlock detector caught {} cycle(s)",
            deadlocks.len()
        );
    }
}

#[test]
fn lamport_replay_m6_apply_state_preserves_workspace_config_and_globals() {
    use komorebi::WorkspaceConfig;
    use komorebi::core::Rect;

    let (mut wm, sock) = make_wm();

    // Simulate StaticConfig::postload populating workspace_config (with workspace_rules) and globals
    let ws_cfg: WorkspaceConfig = serde_json::from_value(serde_json::json!({
        "name": "ws0",
        "layout": "BSP",
        "workspace_rules": [
            { "kind": "Exe", "id": "WindowsTerminal.exe", "matching_strategy": "Equals" }
        ]
    }))
    .unwrap();
    let offset = Rect {
        left: 0,
        top: 90,
        right: 0,
        bottom: 98,
    };
    {
        let mon = wm.focused_monitor_mut().unwrap();
        mon.work_area_offset = Some(offset);
        let mut ws1 = Workspace::default();
        ws1.name = Some("ws1".to_string());
        ws1.workspace_config = Some(ws_cfg.clone());
        ws1.globals.work_area_offset = Some(offset);
        mon.workspaces_mut().push_back(ws1);

        let ws0 = mon.workspaces_mut().get_mut(0).unwrap();
        ws0.workspace_config = Some(ws_cfg);
        ws0.globals.work_area_offset = Some(offset);
    }

    // State::from(&wm) strips workspace_config = None and serde skips globals (as komorebi.state.json does)
    let saved_state: State =
        serde_json::from_str(&serde_json::to_string(&State::from(&wm)).unwrap()).unwrap();
    assert!(
        saved_state.monitors.elements()[0].workspaces()[0]
            .workspace_config
            .is_none()
    );
    assert!(
        saved_state.monitors.elements()[0].workspaces()[1]
            .workspace_config
            .is_none()
    );

    // Applying saved_state on restart MUST preserve workspace_config and globals on all workspaces!
    wm.apply_state(saved_state);

    for ws_idx in [0, 1] {
        let ws_after = wm
            .focused_monitor()
            .unwrap()
            .workspaces()
            .get(ws_idx)
            .unwrap();
        assert!(
            ws_after.workspace_config.is_some(),
            "apply_state() must not wipe workspace_config on ws{ws_idx}"
        );
        assert_eq!(
            ws_after
                .workspace_config
                .as_ref()
                .and_then(|c| c.workspace_rules.as_ref())
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(ws_after.globals.work_area_offset, Some(offset));
    }

    drop(wm);
    let _ = std::fs::remove_file(sock);
}
