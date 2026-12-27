#![deny(clippy::unwrap_used, clippy::expect_used)]

use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use crossbeam_utils::atomic::AtomicConsume;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use crate::REGEX_IDENTIFIERS;
use crate::TRANSPARENCY_BLACKLIST;
use crate::Window;
use crate::WindowManager;
use crate::WindowsApi;
use crate::should_act;

pub static TRANSPARENCY_ENABLED: AtomicBool = AtomicBool::new(false);
pub static TRANSPARENCY_ALPHA: AtomicU8 = AtomicU8::new(200);

static KNOWN_HWNDS: OnceLock<Mutex<Vec<isize>>> = OnceLock::new();
static HAS_KNOWN_HWNDS: AtomicBool = AtomicBool::new(false);
static TRANSPARENCY_WORKER_BUSY: AtomicBool = AtomicBool::new(false);

struct TransparencyWorkerBusyGuard;

impl TransparencyWorkerBusyGuard {
    fn acquire() -> Self {
        TRANSPARENCY_WORKER_BUSY.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for TransparencyWorkerBusyGuard {
    fn drop(&mut self) {
        if let Some(known) = KNOWN_HWNDS.get().and_then(Mutex::try_lock) {
            HAS_KNOWN_HWNDS.store(!known.is_empty(), Ordering::Release);
        }
        TRANSPARENCY_WORKER_BUSY.store(false, Ordering::Release);
    }
}

pub struct Notification;

static CHANNEL: OnceLock<(Sender<Notification>, Receiver<Notification>)> = OnceLock::new();

pub fn known_hwnds() -> Vec<isize> {
    if !HAS_KNOWN_HWNDS.load(Ordering::Acquire) {
        return Vec::new();
    }
    let known = KNOWN_HWNDS.get_or_init(|| Mutex::new(Vec::new())).lock();
    known.iter().copied().collect()
}

pub fn contains_known_hwnd(hwnd: isize) -> bool {
    if !HAS_KNOWN_HWNDS.load(Ordering::Acquire) {
        return false;
    }
    KNOWN_HWNDS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .contains(&hwnd)
}

pub fn channel() -> &'static (Sender<Notification>, Receiver<Notification>) {
    CHANNEL.get_or_init(|| crossbeam_channel::bounded(20))
}

fn event_tx() -> Sender<Notification> {
    channel().0.clone()
}

fn event_rx() -> Receiver<Notification> {
    channel().1.clone()
}

pub fn send_notification() {
    if !TRANSPARENCY_ENABLED.load(Ordering::Acquire)
        && !HAS_KNOWN_HWNDS.load(Ordering::Acquire)
        && !TRANSPARENCY_WORKER_BUSY.load(Ordering::Acquire)
    {
        return;
    }

    if event_tx().try_send(Notification).is_err() {
        tracing::warn!("channel is full; dropping notification")
    }
}

pub fn listen_for_notifications(wm: Arc<Mutex<WindowManager>>) {
    std::thread::spawn(move || {
        loop {
            match handle_notifications(wm.clone()) {
                Ok(()) => {
                    tracing::warn!("restarting finished thread");
                }
                Err(error) => {
                    tracing::warn!("restarting failed thread: {}", error);
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            }
        }
    });
}

pub fn handle_notifications(wm: Arc<Mutex<WindowManager>>) -> color_eyre::Result<()> {
    tracing::info!("listening");

    let receiver = event_rx();
    let _ = event_tx().try_send(Notification);

    let mut applied_transparent: std::collections::HashSet<isize> =
        std::collections::HashSet::new();

    'receiver: for _ in receiver {
        let _busy = TransparencyWorkerBusyGuard::acquire();
        let known_hwnds = KNOWN_HWNDS.get_or_init(|| Mutex::new(Vec::new()));
        if !TRANSPARENCY_ENABLED.load_consume() {
            let drained: Vec<isize> = known_hwnds.lock().drain(..).collect();
            HAS_KNOWN_HWNDS.store(false, Ordering::Release);
            applied_transparent.clear();
            for hwnd in drained {
                if let Err(error) = Window::from(hwnd).opaque() {
                    tracing::error!("failed to make window {hwnd} opaque: {error}")
                }
            }

            continue 'receiver;
        }

        // Snapshot minimal transparency decisions under a brief `wm.lock()`, then drop `wm.lock()`
        // before performing any cross-process Win32/layered-window mutations.
        let mut target_transparent: Vec<isize> = Vec::new();
        let mut target_opaque: Vec<isize> = Vec::new();
        let mut next_known_hwnds: Vec<isize> = Vec::new();

        {
            let state = wm.lock();
            if !TRANSPARENCY_ENABLED.load_consume() {
                drop(state);
                let drained: Vec<isize> = known_hwnds.lock().drain(..).collect();
                HAS_KNOWN_HWNDS.store(false, Ordering::Release);
                applied_transparent.clear();
                for hwnd in drained {
                    if let Err(error) = Window::from(hwnd).opaque() {
                        tracing::error!("failed to make window {hwnd} opaque: {error}")
                    }
                }
                continue 'receiver;
            }

            let focused_monitor_idx = state.focused_monitor_idx();
            let foreground_hwnd = WindowsApi::foreground_window().unwrap_or_default();
            let is_maximized = WindowsApi::is_zoomed(foreground_hwnd);

            'monitors: for (monitor_idx, m) in state.monitors.elements().iter().enumerate() {
                let focused_workspace_idx = m.focused_workspace_idx();

                for (workspace_idx, ws) in m.workspaces().iter().enumerate() {
                    if !ws.tile || workspace_idx != focused_workspace_idx {
                        for window in ws.visible_windows().iter().flatten() {
                            if applied_transparent.contains(&window.hwnd) {
                                target_opaque.push(window.hwnd);
                            }
                        }
                        continue;
                    }

                    if let Some(monocle) = &ws.monocle_container {
                        if let Some(window) = monocle.focused_window() {
                            if monitor_idx == focused_monitor_idx {
                                if applied_transparent.contains(&window.hwnd) {
                                    target_opaque.push(window.hwnd);
                                }
                            } else {
                                target_transparent.push(window.hwnd);
                                next_known_hwnds.push(window.hwnd);
                            }
                        }
                        continue 'monitors;
                    }

                    if is_maximized {
                        if applied_transparent.contains(&foreground_hwnd) {
                            target_opaque.push(foreground_hwnd);
                        }
                        continue 'monitors;
                    }

                    for (idx, c) in ws.containers().iter().enumerate() {
                        let focused_window_idx = c.focused_window_idx();
                        if idx != ws.focused_container_idx() || monitor_idx != focused_monitor_idx {
                            for (window_idx, window) in c.windows().iter().enumerate() {
                                if window_idx == focused_window_idx {
                                    target_transparent.push(window.hwnd);
                                } else {
                                    next_known_hwnds.push(window.hwnd);
                                }
                            }
                        } else {
                            for (window_idx, window) in c.windows().iter().enumerate() {
                                if window_idx != focused_window_idx {
                                    next_known_hwnds.push(window.hwnd);
                                } else if applied_transparent.contains(&window.hwnd) {
                                    target_opaque.push(window.hwnd);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Apply blacklist filtering and Win32 transparency mutations off `wm.lock()`, diffing
        // against `applied_transparent` so unchanged windows incur zero Win32 syscalls/animations.
        let mut next_applied: std::collections::HashSet<isize> =
            std::collections::HashSet::with_capacity(target_transparent.len());

        let has_blacklist = !TRANSPARENCY_BLACKLIST.lock().is_empty();
        for hwnd in target_transparent {
            let mut should_make_transparent = true;
            if has_blacklist {
                let window = Window::from(hwnd);
                if let (Ok(title), Ok((exe_name, path)), Ok(class)) =
                    (window.title(), window.exe_and_path(), window.class())
                {
                    let transparency_blacklist = TRANSPARENCY_BLACKLIST.lock();
                    let regex_identifiers = REGEX_IDENTIFIERS.lock();
                    let is_blacklisted = should_act(
                        &title,
                        &exe_name,
                        &class,
                        &path,
                        &transparency_blacklist,
                        &regex_identifiers,
                    )
                    .is_some();
                    should_make_transparent = !is_blacklisted;
                }
            }

            if should_make_transparent {
                if applied_transparent.contains(&hwnd) {
                    next_applied.insert(hwnd);
                    next_known_hwnds.push(hwnd);
                } else {
                    match Window::from(hwnd).transparent() {
                        Err(error) => {
                            tracing::error!(
                                "failed to make unfocused window {hwnd} transparent: {error}"
                            )
                        }
                        Ok(..) => {
                            next_applied.insert(hwnd);
                            next_known_hwnds.push(hwnd);
                        }
                    }
                }
            } else if applied_transparent.contains(&hwnd) {
                target_opaque.push(hwnd);
            }
        }

        for hwnd in target_opaque {
            if !next_applied.contains(&hwnd)
                && let Err(error) = Window::from(hwnd).opaque()
            {
                tracing::error!("failed to make window {hwnd} opaque: {error}");
            }
        }

        applied_transparent = next_applied;
        {
            let mut known = known_hwnds.lock();
            *known = next_known_hwnds;
            HAS_KNOWN_HWNDS.store(!known.is_empty(), Ordering::Release);
        }
    }

    Ok(())
}
