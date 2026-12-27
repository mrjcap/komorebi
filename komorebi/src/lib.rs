#![warn(clippy::all)]

pub mod animation;
pub mod border_manager;
pub mod cloaked;
pub mod com;
#[macro_use]
pub mod ring;
pub mod container;
pub mod core;
pub mod focus_manager;
pub mod live_resize;
pub mod lockable_sequence;
pub mod monitor;
pub mod monitor_reconciliator;
pub mod pan;
pub mod process_command;
pub mod process_event;
pub mod process_movement;
pub mod reaper;
pub mod scrolling;
pub mod set_window_position;
pub mod splash;
pub mod stackbar_manager;
pub mod state;
pub mod static_config;
pub mod styles;
pub mod theme_manager;
pub mod transparency_manager;
pub mod window;
pub mod window_manager;
pub mod window_manager_event;
pub mod windows_api;
pub mod windows_callbacks;
pub mod winevent;
pub mod winevent_listener;
pub mod workspace;

use lazy_static::lazy_static;
use monitor_reconciliator::MonitorNotification;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

pub use core::*;
pub use komorebi_themes::colour::*;
pub use process_command::*;
pub use process_event::*;
pub use static_config::*;
pub use win32_display_data;
pub use window::*;
pub use window_manager::*;
pub use window_manager_event::*;
pub use windows_api::WindowsApi;
pub use windows_api::*;

use crate::core::config_generation::IdWithIdentifier;
use crate::core::config_generation::MatchingRule;
use crate::core::config_generation::MatchingStrategy;
use crate::core::config_generation::WorkspaceMatchingRule;
use color_eyre::eyre;
use crossbeam_utils::atomic::AtomicCell;
use os_info::Version;
use parking_lot::Mutex;
use parking_lot::RwLock;
use regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use state::State;
use uds_windows::UnixStream;
use which::which;
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

lazy_static! {
    static ref HIDDEN_HWNDS: Arc<Mutex<Vec<isize>>> = Arc::new(Mutex::new(vec![]));
    static ref LAYERED_WHITELIST: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(vec![
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Exe,
            id: String::from("steam.exe"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        }),
    ]));
    static ref TRAY_AND_MULTI_WINDOW_IDENTIFIERS: Arc<Mutex<Vec<MatchingRule>>> =
        Arc::new(Mutex::new(vec![
            MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: String::from("explorer.exe"),
                matching_strategy: Option::from(MatchingStrategy::Equals),
            }),
            MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: String::from("firefox.exe"),
                matching_strategy: Option::from(MatchingStrategy::Equals),
            }),
            MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: String::from("chrome.exe"),
                matching_strategy: Option::from(MatchingStrategy::Equals),
            }),
            MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: String::from("idea64.exe"),
                matching_strategy: Option::from(MatchingStrategy::Equals),
            }),
            MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: String::from("ApplicationFrameHost.exe"),
                matching_strategy: Option::from(MatchingStrategy::Equals),
            }),
            MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: String::from("steam.exe"),
                matching_strategy: Option::from(MatchingStrategy::Equals),
            })
        ]));
    static ref OBJECT_NAME_CHANGE_ON_LAUNCH: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(vec![
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Exe,
            id: String::from("firefox.exe"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        }),
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Exe,
            id: String::from("idea64.exe"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        }),
    ]));
    static ref OBJECT_NAME_CHANGE_TITLE_IGNORE_LIST: Arc<Mutex<Vec<Regex>>> = Arc::new(Mutex::new(Vec::new()));
    static ref TRANSPARENCY_BLACKLIST: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(Vec::new()));
    static ref MONITOR_INDEX_PREFERENCES: Arc<Mutex<HashMap<usize, Rect>>> =
        Arc::new(Mutex::new(HashMap::new()));
    static ref DISPLAY_INDEX_PREFERENCES: Arc<RwLock<HashMap<usize, String>>> =
        Arc::new(RwLock::new(HashMap::new()));
    static ref WORKSPACE_MATCHING_RULES: Arc<Mutex<Vec<WorkspaceMatchingRule>>> =
        Arc::new(Mutex::new(Vec::new()));
    static ref REGEX_IDENTIFIERS: Arc<Mutex<HashMap<String, Regex>>> =
        Arc::new(Mutex::new(HashMap::new()));
    static ref MANAGE_IDENTIFIERS: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(vec![]));
    static ref IGNORE_IDENTIFIERS: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(vec![
        // mstsc.exe creates these on Windows 11 when a WSL process is launched
        // https://github.com/LGUG2Z/komorebi/issues/74
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Class,
            id: String::from("OPContainerClass"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        }),
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Class,
            id: String::from("IHWindowClass"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        }),
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Exe,
            id: String::from("komorebi-bar.exe"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        })
    ]));
    static ref SESSION_FLOATING_APPLICATIONS: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(Vec::new()));
    static ref FLOATING_APPLICATIONS: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(vec![
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Exe,
            id: String::from("komorebi-shortcuts.exe"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        })

    ]));
    static ref PERMAIGNORE_CLASSES: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![
        "Chrome_RenderWidgetHostHWND".to_string(),
    ]));
    static ref WSL2_UI_PROCESSES: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![
        "X410.exe".to_string(),
        "vcxsrv.exe".to_string(),
    ]));
    static ref SLOW_APPLICATION_IDENTIFIERS: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(vec![
        MatchingRule::Simple(IdWithIdentifier {
            kind: ApplicationIdentifier::Exe,
            id: String::from("firefox.exe"),
            matching_strategy: Option::from(MatchingStrategy::Equals),
        }),
    ]));
    static ref DUPLICATE_MONITOR_SERIAL_IDS: Arc<RwLock<Vec<String>>> =
        Arc::new(RwLock::new(Vec::new()));
    pub static ref SUBSCRIPTION_PIPES: Arc<Mutex<HashMap<String, File>>> =
        Arc::new(Mutex::new(HashMap::new()));
    pub static ref SUBSCRIPTION_SOCKETS: Arc<Mutex<HashMap<String, PathBuf>>> =
        Arc::new(Mutex::new(HashMap::new()));
    pub static ref SUBSCRIPTION_SOCKET_OPTIONS: Arc<Mutex<HashMap<String, SubscribeOptions>>> =
        Arc::new(Mutex::new(HashMap::new()));
    static ref TCP_CONNECTIONS: Arc<Mutex<HashMap<String, TcpStream>>> =
        Arc::new(Mutex::new(HashMap::new()));
    static ref HIDING_BEHAVIOUR: Arc<Mutex<HidingBehaviour>> =
        Arc::new(Mutex::new(HidingBehaviour::Cloak));
    pub static ref HOME_DIR: PathBuf = {
        std::env::var("KOMOREBI_CONFIG_HOME").map_or_else(|_| dirs::home_dir().expect("there is no home directory"), |home_path| {
            let home = home_path.replace_env();

            assert!(
                home.is_dir(),
                "$Env:KOMOREBI_CONFIG_HOME is set to '{home_path}', which is not a valid directory"
            );


            home
        })
    };
    pub static ref DATA_DIR: PathBuf = std::env::var_os("KOMOREBI_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::data_local_dir()
                .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
                .expect("there is no local data directory")
                .join("komorebi")
        });
    pub static ref AHK_EXE: String = {
        let mut ahk: String = String::from("autohotkey.exe");

        if let Ok(komorebi_ahk_exe) = std::env::var("KOMOREBI_AHK_EXE")
            && which(&komorebi_ahk_exe).is_ok() {
                ahk = komorebi_ahk_exe;
            }

        ahk
    };
    static ref WINDOWS_11: bool = {
        matches!(
            os_info::get().version(),
            Version::Semantic(_, _, x) if x >= &22000
        )
    };

    // Use app-specific titlebar removal options where possible
    // eg. Windows Terminal, IntelliJ IDEA, Firefox
    static ref NO_TITLEBAR: Arc<Mutex<Vec<MatchingRule>>> = Arc::new(Mutex::new(vec![]));

    static ref WINDOWS_BY_BAR_HWNDS: Arc<Mutex<HashMap<isize, VecDeque<isize>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    static ref FLOATING_WINDOW_TOGGLE_ASPECT_RATIO: Arc<Mutex<AspectRatio>> = Arc::new(Mutex::new(AspectRatio::Predefined(PredefinedAspectRatio::Widescreen)));

    static ref CURRENT_VIRTUAL_DESKTOP: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));

    pub static ref LAYOUT_DEFAULTS: Arc<Mutex<HashMap<DefaultLayout, LayoutDefaultEntry>>> =
        Arc::new(Mutex::new(HashMap::new()));
}

pub static DEFAULT_WORKSPACE_PADDING: AtomicI32 = AtomicI32::new(10);
pub static DEFAULT_CONTAINER_PADDING: AtomicI32 = AtomicI32::new(10);
pub static DEFAULT_RESIZE_DELTA: i32 = 50;

pub static DEFAULT_MOUSE_FOLLOWS_FOCUS: bool = true;
pub static INITIAL_CONFIGURATION_LOADED: AtomicBool = AtomicBool::new(false);
pub static CUSTOM_FFM: AtomicBool = AtomicBool::new(false);
pub static SESSION_ID: AtomicU32 = AtomicU32::new(0);

pub static REMOVE_TITLEBARS: AtomicBool = AtomicBool::new(false);

pub static SLOW_APPLICATION_COMPENSATION_TIME: AtomicU64 = AtomicU64::new(20);

pub static WINDOW_HANDLING_BEHAVIOUR: AtomicCell<WindowHandlingBehaviour> =
    AtomicCell::new(WindowHandlingBehaviour::Sync);

shadow_rs::shadow!(build);

pub const PUBLIC_KEY: [u8; 32] = [
    0x5a, 0x69, 0x4a, 0xe1, 0x3c, 0x4b, 0xc8, 0x4e, 0xc3, 0x79, 0x0f, 0xab, 0x27, 0x6b, 0x7e, 0xdd,
    0x6b, 0x39, 0x6f, 0xa2, 0xc3, 0x9f, 0x3d, 0x48, 0xf2, 0x72, 0x56, 0x41, 0x1b, 0xc8, 0x08, 0xdb,
];

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
pub struct License {
    #[serde(rename = "hasValidSubscription")]
    pub has_valid_subscription: bool,
    pub timestamp: i64,
    #[serde(rename = "currentEndPeriod")]
    pub current_end_period: Option<i64>,
    pub signature: String,
}

/// A trait for types that can be marked as locked or unlocked.
pub trait Lockable {
    /// Returns `true` if the item is locked.
    fn locked(&self) -> bool;
    /// Sets the locked state of the item.
    fn set_locked(&mut self, locked: bool) -> &mut Self;
}

#[must_use]
pub fn current_virtual_desktop() -> Option<Vec<u8>> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    let read_win11 = || {
        hkcu.open_subkey(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops")
            .ok()
            .and_then(
                |desktops| match desktops.get_raw_value("CurrentVirtualDesktop") {
                    Ok(current) => Option::from(current.bytes),
                    Err(_) => None,
                },
            )
    };

    let read_win10 = || {
        hkcu.open_subkey(format!(
            r#"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SessionInfo\{}\VirtualDesktops"#,
            SESSION_ID.load(Ordering::SeqCst)
        ))
        .ok()
        .and_then(
            |desktops| match desktops.get_raw_value("CurrentVirtualDesktop") {
                Ok(current) => Option::from(current.bytes),
                Err(_) => None,
            },
        )
    };

    // Check the OS-appropriate registry path first so Windows 11 avoids a guaranteed failed
    // SessionInfo key open + String allocation on every event/command.
    let current = if *WINDOWS_11 {
        read_win11().or_else(read_win10)
    } else {
        read_win10().or_else(read_win11)
    };

    // For Win10 users that do not use virtual desktops, the CurrentVirtualDesktop value will not
    // exist until one has been created in the task view

    // The registry value will also not exist on user login if virtual desktops have been created
    // but the task view has not been initiated

    // In both of these cases, we return None, and the virtual desktop validation will never run. In
    // the latter case, if the user desires this validation after initiating the task view, komorebi
    // should be restarted, and then when this // fn runs again for the first time, it will pick up
    // the value of CurrentVirtualDesktop and validate against it accordingly
    current.map(std::borrow::Cow::into_owned)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum NotificationEvent {
    WindowManager(WindowManagerEvent),
    Socket(SocketMessage),
    Monitor(MonitorNotification),
    VirtualDesktop(VirtualDesktopNotification),
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum VirtualDesktopNotification {
    EnteredAssociatedVirtualDesktop,
    LeftAssociatedVirtualDesktop,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Notification {
    pub event: NotificationEvent,
    pub state: State,
}

pub fn has_subscribers() -> bool {
    let sockets = SUBSCRIPTION_SOCKETS.lock();
    let pipes = SUBSCRIPTION_PIPES.lock();
    !sockets.is_empty() || !pipes.is_empty()
}

pub fn has_filtered_subscribers() -> bool {
    let sockets = SUBSCRIPTION_SOCKETS.lock();
    if sockets.is_empty() {
        return false;
    }
    let options = SUBSCRIPTION_SOCKET_OPTIONS.lock();
    sockets.keys().any(|socket| {
        options
            .get(socket)
            .copied()
            .unwrap_or_default()
            .filter_state_changes
    })
}

const fn is_override_notification_event(event: &NotificationEvent) -> bool {
    matches!(
        event,
        NotificationEvent::Socket(SocketMessage::AddSubscriberSocket(_))
            | NotificationEvent::Socket(SocketMessage::AddSubscriberSocketWithOptions(_, _))
            | NotificationEvent::Socket(SocketMessage::Theme(_))
            | NotificationEvent::Socket(SocketMessage::ReloadStaticConfiguration(_))
            | NotificationEvent::WindowManager(WindowManagerEvent::TitleUpdate(_, _))
            | NotificationEvent::WindowManager(WindowManagerEvent::Show(_, _))
            | NotificationEvent::WindowManager(WindowManagerEvent::Uncloak(_, _))
    )
}

pub fn has_subscribers_for_event(event: &NotificationEvent, state_has_been_modified: bool) -> bool {
    let sockets = SUBSCRIPTION_SOCKETS.lock();
    let pipes = SUBSCRIPTION_PIPES.lock();
    if !pipes.is_empty() {
        return true;
    }
    if sockets.is_empty() {
        return false;
    }
    let is_override_event = is_override_notification_event(event);
    if state_has_been_modified || is_override_event {
        return true;
    }
    let options = SUBSCRIPTION_SOCKET_OPTIONS.lock();
    sockets.keys().any(|socket| {
        !options
            .get(socket)
            .copied()
            .unwrap_or_default()
            .filter_state_changes
    })
}

pub fn notify_subscribers(
    notification: Notification,
    state_has_been_modified: bool,
) -> eyre::Result<()> {
    let mut sockets = SUBSCRIPTION_SOCKETS.lock();
    let mut pipes = SUBSCRIPTION_PIPES.lock();
    if sockets.is_empty() && pipes.is_empty() {
        return Ok(());
    }

    let is_override_event = is_override_notification_event(&notification.event);

    let mut options = SUBSCRIPTION_SOCKET_OPTIONS.lock();
    let any_socket_needs_send = sockets.keys().any(|socket| {
        let apply_state_filter = options
            .get(socket)
            .copied()
            .unwrap_or_default()
            .filter_state_changes;
        !apply_state_filter || state_has_been_modified || is_override_event
    });

    if !any_socket_needs_send && pipes.is_empty() {
        return Ok(());
    }

    let notification = &serde_json::to_string(&notification)?;
    let mut stale_sockets = vec![];

    for (socket, path) in &mut *sockets {
        let apply_state_filter = (*options)
            .get(socket)
            .copied()
            .unwrap_or_default()
            .filter_state_changes;

        if !apply_state_filter || state_has_been_modified || is_override_event {
            match UnixStream::connect(path) {
                Ok(mut stream) => {
                    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(500)));
                    if let Err(error) = stream.write_all(notification.as_bytes()) {
                        tracing::warn!(
                            "failed writing notification to subscriber {socket}: {error}; marking stale"
                        );
                        stale_sockets.push(socket.clone());
                    } else {
                        tracing::debug!("pushed notification to subscriber: {socket}");
                    }
                }
                Err(_) => {
                    stale_sockets.push(socket.clone());
                }
            }
        }
    }

    for socket in stale_sockets {
        tracing::warn!("removing stale subscription: {socket}");
        sockets.remove(&socket);
        options.remove(&socket);
    }

    let mut stale_pipes = vec![];
    for (subscriber, pipe) in &mut *pipes {
        match writeln!(pipe, "{notification}") {
            Ok(()) => {
                tracing::debug!("pushed notification to subscriber: {subscriber}");
            }
            Err(error) => {
                // ERROR_FILE_NOT_FOUND (2), ERROR_BROKEN_PIPE (109),
                // ERROR_NO_DATA (232), ERROR_PIPE_NOT_CONNECTED (233)
                if let Some(2 | 109 | 232 | 233) = error.raw_os_error() {
                    stale_pipes.push(subscriber.clone());
                } else {
                    tracing::warn!(
                        "failed writing notification to pipe subscriber {subscriber}: {error}"
                    );
                }
            }
        }
    }

    for subscriber in stale_pipes {
        tracing::warn!("removing stale subscription: {}", subscriber);
        pipes.remove(&subscriber);
    }

    Ok(())
}

pub fn load_configuration() -> eyre::Result<()> {
    let config_pwsh = HOME_DIR.join("komorebi.ps1");
    let config_ahk = HOME_DIR.join("komorebi.ahk");

    if config_pwsh.exists() {
        let powershell_exe = if which("pwsh.exe").is_ok() {
            "pwsh.exe"
        } else {
            "powershell.exe"
        };

        tracing::info!("loading configuration file: {}", config_pwsh.display());

        Command::new(powershell_exe)
            .arg(config_pwsh.as_os_str())
            .output()?;
    } else if config_ahk.exists() && which(&*AHK_EXE).is_ok() {
        tracing::info!("loading configuration file: {}", config_ahk.display());

        Command::new(&*AHK_EXE)
            .arg(config_ahk.as_os_str())
            .output()?;
    }

    Ok(())
}

#[cfg(test)]
mod runtime_perf_tests {
    use super::*;
    use crate::container::Container;
    use crate::monitor::Monitor;
    use crate::ring::Ring;
    use crate::state::State;
    use crate::window::Window;
    use crate::window_manager::WindowManager;
    use crate::workspace::Workspace;
    use std::sync::atomic::Ordering;

    fn build_test_wm() -> (WindowManager, PathBuf) {
        let (_tx, rx) = crossbeam_channel::unbounded();
        let mut monitors = Ring::default();
        let mut mon = Monitor::placeholder();
        let mut ws = Workspace {
            name: Some(String::from("main")),
            ..Default::default()
        };
        let mut c = Container::default();
        c.windows_mut().push_back(Window::from(1001));
        ws.containers_mut().push_back(c);
        mon.workspaces_mut().push_back(ws);
        monitors.elements_mut().push_back(mon);

        let sock_path = std::env::temp_dir().join(format!(
            "komorebi_runtime_perf_test_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let command_listener = uds_windows::UnixListener::bind(&sock_path).unwrap();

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
    fn state_has_been_modified_matches_stripped_state_semantics() {
        let (mut wm, sock_path) = build_test_wm();
        let snapshot = State::from(&wm);

        assert!(!snapshot.has_been_modified(&wm));

        // Stripped fields in State::from(&wm) must not trigger false positives
        wm.monitors.elements_mut()[0].workspaces_mut()[0].preselected_container_idx = Some(0);
        assert!(!snapshot.has_been_modified(&wm));

        // Tracked field mutations must be detected
        wm.is_paused = true;
        assert!(snapshot.has_been_modified(&wm));
        wm.is_paused = false;
        assert!(!snapshot.has_been_modified(&wm));

        // Container changes inside a workspace must be detected
        wm.monitors.elements_mut()[0].workspaces_mut()[0]
            .containers_mut()
            .push_back(Container::default());
        assert!(snapshot.has_been_modified(&wm));

        drop(wm);
        let _ = std::fs::remove_file(sock_path);
    }

    #[test]
    fn disabled_managers_do_not_enqueue_notifications() {
        let prev_transparency =
            transparency_manager::TRANSPARENCY_ENABLED.swap(false, Ordering::SeqCst);
        let prev_stackbar = stackbar_manager::STACKBAR_MODE.swap(StackbarMode::Never);
        let prev_border = border_manager::BORDER_ENABLED.swap(false, Ordering::SeqCst);

        while transparency_manager::channel().1.try_recv().is_ok() {}
        while stackbar_manager::channel().1.try_recv().is_ok() {}
        while border_manager::channel().1.try_recv().is_ok() {}

        transparency_manager::send_notification();
        stackbar_manager::send_notification();
        border_manager::send_notification(None);

        let transparency_empty = transparency_manager::channel().1.try_recv().is_err();
        let stackbar_empty = stackbar_manager::channel().1.try_recv().is_err();
        let border_empty = border_manager::channel().1.try_recv().is_err();
        let border_none = border_manager::window_border(1001).is_none();

        transparency_manager::TRANSPARENCY_ENABLED.store(prev_transparency, Ordering::SeqCst);
        stackbar_manager::STACKBAR_MODE.store(prev_stackbar);
        border_manager::BORDER_ENABLED.store(prev_border, Ordering::SeqCst);

        assert!(transparency_empty);
        assert!(stackbar_empty);
        assert!(border_empty);
        assert!(border_none);
    }

    #[test]
    fn lamport_replay_canonical_rule_lock_order_stress() {
        let mut handles = Vec::new();
        for t in 0..4 {
            handles.push(std::thread::spawn(move || {
                for i in 0..300 {
                    let _re = REGEX_IDENTIFIERS.lock();
                    let _on = OBJECT_NAME_CHANGE_ON_LAUNCH.lock();
                    drop(_on);
                    drop(_re);
                    window::evict_meta_cache((t * 1000 + i) as isize);
                }
            }));
        }
        for h in handles {
            h.join().expect("rule lock stress thread must finish");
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
}
