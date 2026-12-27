#![deny(clippy::unwrap_used, clippy::expect_used)]

use crate::DATA_DIR;
use crate::HIDING_BEHAVIOUR;
use crate::HidingBehaviour;
use crate::NotificationEvent;
use crate::Window;
use crate::WindowManager;
use crate::WindowManagerEvent;
use crate::border_manager;
use crate::notify_subscribers;
use crate::winevent::WinEvent;

use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use lazy_static::lazy_static;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

lazy_static! {
    pub static ref HWNDS_CACHE: Arc<Mutex<HashMap<isize, (usize, usize)>>> =
        Arc::new(Mutex::new(HashMap::new()));
}

pub struct ReaperNotification(pub HashMap<isize, (usize, usize)>);

static CHANNEL: OnceLock<(Sender<ReaperNotification>, Receiver<ReaperNotification>)> =
    OnceLock::new();

pub fn channel() -> &'static (Sender<ReaperNotification>, Receiver<ReaperNotification>) {
    CHANNEL.get_or_init(|| crossbeam_channel::bounded(50))
}

fn event_tx() -> Sender<ReaperNotification> {
    channel().0.clone()
}

fn event_rx() -> Receiver<ReaperNotification> {
    channel().1.clone()
}

pub fn send_notification(hwnds: HashMap<isize, (usize, usize)>) {
    if event_tx().try_send(ReaperNotification(hwnds)).is_err() {
        tracing::warn!("channel is full; dropping notification")
    }
}

pub fn listen_for_notifications(
    wm: Arc<Mutex<WindowManager>>,
    known_hwnds: HashMap<isize, (usize, usize)>,
) {
    watch_for_orphans(known_hwnds);

    std::thread::spawn(move || {
        loop {
            match handle_notifications(wm.clone()) {
                Ok(()) => {
                    tracing::warn!("restarting finished thread");
                }
                Err(error) => {
                    tracing::warn!("restarting failed thread: {}", error);
                }
            }
        }
    });
}

struct BatchOutcome {
    update_borders: bool,
    known_hwnds_changed: bool,
}

#[allow(deprecated)]
fn is_orphan_window(window: Window, hiding_behaviour: HidingBehaviour) -> bool {
    !window.is_window()
        || (
            // This one is a hack because WINWORD.EXE is an absolute trainwreck of an app
            // when multiple docs are open, it keeps open an invisible window, with WS_EX_LAYERED
            // (A STYLE THAT THE REGULAR WINDOWS NEED IN ORDER TO BE MANAGED!) when one of the
            // docs is closed
            //
            // I hate every single person who worked on Microsoft Office 365, especially Word
            !window.is_visible()
            // We cannot execute this lovely hack if the user is using HidingBehaviour::Hide because
            // it will result in legitimate hidden, non-visible windows being yeeted from the state
            && !matches!(hiding_behaviour, HidingBehaviour::Hide)
        )
}

fn locate_window(wm: &WindowManager, hwnd: isize, hint: (usize, usize)) -> Option<(usize, usize)> {
    let (hint_m, hint_w) = hint;
    if wm
        .monitors()
        .get(hint_m)
        .and_then(|monitor| monitor.workspaces().get(hint_w))
        .is_some_and(|workspace| workspace.contains_window(hwnd))
    {
        return Some((hint_m, hint_w));
    }

    for (m_idx, monitor) in wm.monitors().iter().enumerate() {
        for (w_idx, workspace) in monitor.workspaces().iter().enumerate() {
            if workspace.contains_window(hwnd) {
                return Some((m_idx, w_idx));
            }
        }
    }

    None
}

fn process_notification_batch<F, N>(
    wm: &mut WindowManager,
    cache_lock: &Mutex<HashMap<isize, (usize, usize)>>,
    orphan_hwnds: &HashMap<isize, (usize, usize)>,
    is_orphan: F,
    mut on_destroy: N,
) -> color_eyre::Result<BatchOutcome>
where
    F: Fn(Window) -> bool,
    N: FnMut(&WindowManager, Window) -> color_eyre::Result<()>,
{
    let mut update_borders = false;
    let mut known_hwnds_changed = false;

    for (hwnd, hint) in orphan_hwnds {
        let Some((m_idx, w_idx)) = locate_window(wm, *hwnd, *hint) else {
            tracing::debug!(
                "skipping stale reaper notification for window ({}); no longer in any workspace",
                hwnd,
            );
            crate::window::evict_meta_cache(*hwnd);
            if wm.known_hwnds.remove(hwnd).is_some() {
                known_hwnds_changed = true;
            }
            cache_lock.lock().remove(hwnd);
            continue;
        };

        let window = Window::from(*hwnd);
        if !is_orphan(window) {
            tracing::debug!(
                "skipping reaper notification for live window ({}) on monitor: {}, workspace: {}",
                hwnd,
                m_idx,
                w_idx,
            );
            if wm.known_hwnds.insert(*hwnd, (m_idx, w_idx)) != Some((m_idx, w_idx)) {
                known_hwnds_changed = true;
            }
            cache_lock.lock().insert(*hwnd, (m_idx, w_idx));
            continue;
        }

        let mut removed = false;
        if let Some(monitor) = wm.monitors_mut().get_mut(m_idx) {
            let focused_workspace_idx = monitor.focused_workspace_idx();

            if let Some(workspace) = monitor.workspaces_mut().get_mut(w_idx) {
                match workspace.remove_window(*hwnd) {
                    Ok(()) => {
                        removed = true;
                        if focused_workspace_idx == w_idx {
                            // If this is not a focused workspace there is no need to update the
                            // workspace or the borders. That will already be done when the user
                            // changes to this workspace.
                            if let Err(error) = workspace.update() {
                                tracing::warn!(
                                    "error updating workspace after reaping orphan window ({}) on monitor: {}, workspace: {}. Error: {}",
                                    hwnd,
                                    m_idx,
                                    w_idx,
                                    error,
                                );
                            }
                            update_borders = true;
                        }
                        tracing::info!(
                            "reaped orphan window ({}) on monitor: {}, workspace: {}",
                            hwnd,
                            m_idx,
                            w_idx,
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            "error reaping orphan window ({}) on monitor: {}, workspace: {}. Error: {}",
                            hwnd,
                            m_idx,
                            w_idx,
                            error,
                        );
                        cache_lock.lock().insert(*hwnd, (m_idx, w_idx));
                    }
                }
            }
        }

        if removed {
            crate::window::evict_meta_cache(*hwnd);
            if wm.known_hwnds.remove(hwnd).is_some() {
                known_hwnds_changed = true;
            }
            cache_lock.lock().remove(hwnd);
            if let Err(error) = on_destroy(wm, window) {
                tracing::warn!(
                    "error notifying destroy for reaped orphan window ({}): {}",
                    hwnd,
                    error,
                );
            }
        }
    }

    Ok(BatchOutcome {
        update_borders,
        known_hwnds_changed,
    })
}

fn handle_notifications(wm: Arc<Mutex<WindowManager>>) -> color_eyre::Result<()> {
    tracing::info!("listening");

    let receiver = event_rx();

    for notification in receiver {
        let orphan_hwnds = notification.0;
        let mut wm = wm.lock();
        let hiding_behaviour = *HIDING_BEHAVIOUR.lock();

        let outcome = process_notification_batch(
            &mut wm,
            &HWNDS_CACHE,
            &orphan_hwnds,
            |window| is_orphan_window(window, hiding_behaviour),
            |wm, window| {
                notify_subscribers(
                    crate::Notification {
                        event: NotificationEvent::WindowManager(WindowManagerEvent::Destroy(
                            WinEvent::ObjectDestroy,
                            window,
                        )),
                        state: wm.into(),
                    },
                    true,
                )?;
                Ok(())
            },
        )?;

        if outcome.update_borders {
            border_manager::send_notification(None);
        }

        if outcome.known_hwnds_changed {
            // Save to file
            let hwnd_json = DATA_DIR.join("komorebi.hwnd.json");
            let file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .create(true)
                .open(hwnd_json)?;

            serde_json::to_writer_pretty(&file, &wm.known_hwnds.keys().collect::<Vec<_>>())?;
        }
    }

    Ok(())
}

fn watch_for_orphans(known_hwnds: HashMap<isize, (usize, usize)>) {
    // Cache current hwnds
    {
        let mut cache = HWNDS_CACHE.lock();
        *cache = known_hwnds;
    }

    std::thread::spawn(move || {
        loop {
            match find_orphans() {
                Ok(()) => {
                    tracing::warn!("restarting finished thread");
                }
                Err(error) => {
                    if cfg!(debug_assertions) {
                        tracing::error!("restarting failed thread: {:?}", error)
                    } else {
                        tracing::error!("restarting failed thread: {}", error)
                    }
                }
            }
        }
    });
}

fn collect_and_send_orphans(
    cache_lock: &Mutex<HashMap<isize, (usize, usize)>>,
    tx: &Sender<ReaperNotification>,
    hiding_behaviour: HidingBehaviour,
) -> color_eyre::Result<()> {
    // Snapshot cached entries under a brief lock, then run `IsWindow` / `IsWindowVisible`
    // syscalls WITHOUT holding `HWNDS_CACHE.lock()` so `win_event_hook` never contends on it.
    let snapshot: Vec<(isize, (usize, usize))> = {
        let cache = cache_lock.lock();
        if cache.is_empty() {
            return Ok(());
        }
        cache.iter().map(|(&h, &loc)| (h, loc)).collect()
    };

    let mut orphan_hwnds = HashMap::new();
    for (hwnd, (m_idx, w_idx)) in snapshot {
        let window = Window::from(hwnd);
        if is_orphan_window(window, hiding_behaviour) {
            orphan_hwnds.insert(window.hwnd, (m_idx, w_idx));
        }
    }

    if !orphan_hwnds.is_empty() {
        {
            let mut cache = cache_lock.lock();
            cache.retain(|h, _| !orphan_hwnds.contains_key(h));
        }

        // Send handles to remove after releasing HWNDS_CACHE.lock() to prevent
        // a 3-way lock/channel deadlock with WindowManager::update_known_hwnds()
        tx.send(ReaperNotification(orphan_hwnds))?;
    }

    Ok(())
}

fn find_orphans() -> color_eyre::Result<()> {
    tracing::info!("watching");

    let tx = event_tx();

    loop {
        std::thread::sleep(Duration::from_millis(20));
        let hiding_behaviour = *HIDING_BEHAVIOUR.lock();

        collect_and_send_orphans(&HWNDS_CACHE, &tx, hiding_behaviour)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rect;
    use crate::container::Container;
    use crate::monitor;
    use crate::workspace::Workspace;
    use std::path::PathBuf;
    use std::time::Instant;
    use uuid::Uuid;

    struct TestContext {
        socket_path: PathBuf,
    }

    impl Drop for TestContext {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }

    fn setup_wm_with_two_workspaces() -> color_eyre::Result<(WindowManager, TestContext)> {
        let (_sender, receiver) = crossbeam_channel::bounded(1);
        let socket_path =
            std::env::temp_dir().join(format!("komorebi-reaper-test-{}.sock", Uuid::new_v4()));
        let mut wm = WindowManager::new(receiver, Some(socket_path.clone()))?;

        let mut m = monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestMonitor".to_string(),
            "TestDevice".to_string(),
            "TestDeviceID".to_string(),
            Some("TestMonitorID".to_string()),
        );
        // Add a second workspace (index 1) while workspace 0 stays focused
        m.workspaces_mut().push_back(Workspace::default());
        wm.monitors_mut().push_back(m);

        Ok((wm, TestContext { socket_path }))
    }

    fn add_window_to_workspace(
        wm: &mut WindowManager,
        m_idx: usize,
        w_idx: usize,
        hwnd: isize,
    ) -> color_eyre::Result<()> {
        let mut container = Container::default();
        container.windows_mut().push_back(Window::from(hwnd));
        if let Some(monitor) = wm.monitors_mut().get_mut(m_idx)
            && let Some(workspace) = monitor.workspaces_mut().get_mut(w_idx)
        {
            workspace.containers_mut().push_back(container);
        }
        Ok(())
    }

    #[test]
    fn reap_stale_snapshot_relocates_dead_window_without_permanent_orphan() -> color_eyre::Result<()>
    {
        // Reproduces Ext08_ReaperRace 4-step counterexample:
        // 1. Window 1001 starts on (0, 0) with known_hwnds[1001] = (0, 0).
        // 2. Window 1001 moves to (0, 1) without updating known_hwnds/HWNDS_CACHE (stale snapshot).
        // 3. Window 1001 dies; find_orphans removes it from HWNDS_CACHE and sends hint (0, 0).
        // 4. handle_notifications must locate and reap 1001 from (0, 1), not leave a permanent dead orphan.
        let (mut wm, _ctx) = setup_wm_with_two_workspaces()?;
        let hwnd = 1001_isize;

        add_window_to_workspace(&mut wm, 0, 1, hwnd)?;
        wm.known_hwnds.insert(hwnd, (0, 0));

        let cache = Mutex::new(HashMap::new()); // find_orphans already drained hwnd
        let stale_notification = HashMap::from([(hwnd, (0, 0))]);
        let mut destroyed = Vec::new();

        process_notification_batch(
            &mut wm,
            &cache,
            &stale_notification,
            |_| true,
            |_wm, window| {
                destroyed.push(window.hwnd);
                Ok(())
            },
        )?;

        let ws1_contains = wm
            .monitors()
            .front()
            .and_then(|m| m.workspaces().get(1))
            .is_some_and(|ws| ws.contains_window(hwnd));

        assert!(
            !ws1_contains,
            "dead window must not remain permanently orphaned on workspace 1"
        );
        assert!(
            !wm.known_hwnds.contains_key(&hwnd),
            "reaped window must be removed from wm.known_hwnds"
        );
        assert!(
            !cache.lock().contains_key(&hwnd),
            "reaped window must not remain in HWNDS_CACHE"
        );
        assert_eq!(
            destroyed,
            vec![hwnd],
            "reaping relocated dead window must emit exactly one Destroy notification"
        );

        Ok(())
    }

    #[test]
    fn reap_already_removed_window_does_not_emit_bogus_destroy() -> color_eyre::Result<()> {
        let (mut wm, _ctx) = setup_wm_with_two_workspaces()?;
        let hwnd = 2002_isize;

        let cache = Mutex::new(HashMap::new());
        let stale_notification = HashMap::from([(hwnd, (0, 0))]);
        let mut destroyed = Vec::new();

        let outcome = process_notification_batch(
            &mut wm,
            &cache,
            &stale_notification,
            |_| true,
            |_wm, window| {
                destroyed.push(window.hwnd);
                Ok(())
            },
        )?;

        assert!(
            destroyed.is_empty(),
            "must not emit bogus Destroy notification when window is not in any workspace"
        );
        assert!(
            !outcome.update_borders,
            "must not trigger border update when no window was actually removed"
        );

        Ok(())
    }

    #[test]
    fn reap_reverified_live_window_is_not_evicted_and_cache_is_restored() -> color_eyre::Result<()>
    {
        let (mut wm, _ctx) = setup_wm_with_two_workspaces()?;
        let hwnd = 3003_isize;

        add_window_to_workspace(&mut wm, 0, 0, hwnd)?;
        wm.known_hwnds.insert(hwnd, (0, 0));

        let cache = Mutex::new(HashMap::new()); // find_orphans drained hwnd before sending
        let notification = HashMap::from([(hwnd, (0, 0))]);
        let mut destroyed = Vec::new();

        let outcome = process_notification_batch(
            &mut wm,
            &cache,
            &notification,
            |_| false, // Re-verification under wm.lock() shows window is alive/visible
            |_wm, window| {
                destroyed.push(window.hwnd);
                Ok(())
            },
        )?;

        let ws0_contains = wm
            .monitors()
            .front()
            .and_then(|m| m.workspaces().front())
            .is_some_and(|ws| ws.contains_window(hwnd));

        assert!(
            ws0_contains,
            "live window must not be evicted from workspace"
        );
        assert_eq!(
            wm.known_hwnds.get(&hwnd),
            Some(&(0, 0)),
            "live window must remain in wm.known_hwnds"
        );
        assert_eq!(
            cache.lock().get(&hwnd),
            Some(&(0, 0)),
            "live window must be restored to HWNDS_CACHE"
        );
        assert!(
            destroyed.is_empty(),
            "must not emit Destroy notification for a live window"
        );
        assert!(!outcome.update_borders);

        Ok(())
    }

    #[test]
    fn find_orphans_releases_cache_lock_before_blocking_channel_send() -> color_eyre::Result<()> {
        let hwnd = 4004_isize; // Synthetic HWND: !Window::from(4004).is_window() is true
        let cache = Arc::new(Mutex::new(HashMap::from([(hwnd, (0, 0))])));
        let (tx, rx) = crossbeam_channel::bounded::<ReaperNotification>(1);

        // Fill the bounded channel so the next send blocks
        tx.send(ReaperNotification(HashMap::new()))?;

        let cache_clone = Arc::clone(&cache);
        let tx_clone = tx.clone();
        let handle = std::thread::spawn(move || {
            collect_and_send_orphans(&cache_clone, &tx_clone, HidingBehaviour::Minimize)
        });

        // Wait up to 500ms for collect_and_send_orphans to drain the cache AND release the lock
        // while still blocked on tx.send(...).
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut lock_released_while_send_blocked = false;
        while Instant::now() < deadline {
            if let Some(guard) = cache.try_lock()
                && guard.is_empty()
            {
                lock_released_while_send_blocked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Always drain the channel so the spawned thread exits cleanly even on failure
        let _ = rx.recv_timeout(Duration::from_millis(200));
        let forwarded = rx.recv_timeout(Duration::from_millis(200))?;
        assert!(forwarded.0.contains_key(&hwnd));

        match handle.join() {
            Ok(res) => res?,
            Err(_) => color_eyre::eyre::bail!("collect_and_send_orphans thread panicked"),
        }

        assert!(
            lock_released_while_send_blocked,
            "HWNDS_CACHE lock must be released before blocking on bounded channel send"
        );

        Ok(())
    }

    #[test]
    fn lamport_replay_reaper_batch_isolates_per_hwnd_destroy_errors() -> color_eyre::Result<()> {
        let (mut wm, _ctx) = setup_wm_with_two_workspaces()?;
        let w1: isize = 8001;
        let w2: isize = 8002;
        add_window_to_workspace(&mut wm, 0, 0, w1)?;
        add_window_to_workspace(&mut wm, 0, 0, w2)?;
        wm.update_known_hwnds();

        let cache: Mutex<HashMap<isize, (usize, usize)>> = Mutex::new(HashMap::new());
        let batch = HashMap::from([(w1, (0, 0)), (w2, (0, 0))]);
        let mut seen = Vec::new();
        let outcome = process_notification_batch(
            &mut wm,
            &cache,
            &batch,
            |_| true,
            |_wm, win| {
                seen.push(win.hwnd);
                if win.hwnd == w1 {
                    color_eyre::eyre::bail!("simulated subscriber failure on w1");
                }
                Ok(())
            },
        )?;

        assert!(outcome.known_hwnds_changed);
        assert_eq!(seen.len(), 2, "error on w1 must not abort reaping w2");
        assert!(!wm.known_hwnds.contains_key(&w1));
        assert!(!wm.known_hwnds.contains_key(&w2));
        Ok(())
    }
}
