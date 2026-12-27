mod stackbar;

use crate::DEFAULT_CONTAINER_PADDING;
use crate::WindowManager;
use crate::WindowsApi;
use crate::container::Container;
use crate::core::Rect;
use crate::core::StackbarLabel;
use crate::core::StackbarMode;
use crate::stackbar_manager::stackbar::Stackbar;
use crate::workspace::Workspace;
use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use crossbeam_utils::atomic::AtomicCell;
use crossbeam_utils::atomic::AtomicConsume;
use lazy_static::lazy_static;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

pub static STACKBAR_FONT_SIZE: AtomicI32 = AtomicI32::new(0); // 0 will produce the system default
pub static STACKBAR_FOCUSED_TEXT_COLOUR: AtomicU32 = AtomicU32::new(16777215); // white
pub static STACKBAR_UNFOCUSED_TEXT_COLOUR: AtomicU32 = AtomicU32::new(11776947); // gray text
pub static STACKBAR_TAB_BACKGROUND_COLOUR: AtomicU32 = AtomicU32::new(3355443); // gray
pub static STACKBAR_TAB_HEIGHT: AtomicI32 = AtomicI32::new(40);
pub static STACKBAR_TAB_WIDTH: AtomicI32 = AtomicI32::new(200);
pub static STACKBAR_LABEL: AtomicCell<StackbarLabel> = AtomicCell::new(StackbarLabel::Title);
pub static STACKBAR_MODE: AtomicCell<StackbarMode> = AtomicCell::new(StackbarMode::Never);

pub static STACKBAR_TEMPORARILY_DISABLED: AtomicBool = AtomicBool::new(false);
static HAS_ACTIVE_STACKBARS: AtomicBool = AtomicBool::new(false);
static STACKBAR_WORKER_BUSY: AtomicBool = AtomicBool::new(false);

struct StackbarWorkerBusyGuard;

impl StackbarWorkerBusyGuard {
    fn acquire() -> Self {
        STACKBAR_WORKER_BUSY.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for StackbarWorkerBusyGuard {
    fn drop(&mut self) {
        if let Some(stackbars) = STACKBAR_STATE.try_lock() {
            HAS_ACTIVE_STACKBARS.store(!stackbars.is_empty(), Ordering::Release);
        }
        STACKBAR_WORKER_BUSY.store(false, Ordering::Release);
    }
}

lazy_static! {
    pub static ref STACKBAR_STATE: Mutex<HashMap<String, Stackbar>> = Mutex::new(HashMap::new());
    pub static ref STACKBAR_FONT_FAMILY: Mutex<Option<String>> = Mutex::new(None);
    static ref STACKBARS_MONITORS: Mutex<HashMap<String, usize>> = Mutex::new(HashMap::new());
    static ref STACKBARS_CONTAINERS: Mutex<HashMap<isize, Container>> = Mutex::new(HashMap::new());
}

pub struct Notification;

static CHANNEL: OnceLock<(Sender<Notification>, Receiver<Notification>)> = OnceLock::new();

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
    if (matches!(STACKBAR_MODE.load(), StackbarMode::Never)
        || STACKBAR_TEMPORARILY_DISABLED.load(Ordering::Acquire))
        && !HAS_ACTIVE_STACKBARS.load(Ordering::Acquire)
        && !STACKBAR_WORKER_BUSY.load(Ordering::Acquire)
    {
        return;
    }

    if event_tx().try_send(Notification).is_err() {
        tracing::warn!("channel is full; dropping notification")
    }
}

pub fn should_have_stackbar(window_count: usize) -> bool {
    should_have_stackbar_for_mode(STACKBAR_MODE.load(), window_count)
}

const fn should_have_stackbar_for_mode(mode: StackbarMode, window_count: usize) -> bool {
    match mode {
        StackbarMode::Always => window_count > 0,
        StackbarMode::OnStack => window_count > 1,
        StackbarMode::Never => false,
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

trait StackbarOps: Sized {
    fn create_bar(id: &str) -> color_eyre::Result<Self>;
    fn destroy_bar(&self) -> color_eyre::Result<()>;
    fn update_bar(
        &mut self,
        container_padding: i32,
        container: &mut Container,
        rect: &Rect,
    ) -> color_eyre::Result<()>;
}

impl StackbarOps for Stackbar {
    fn create_bar(id: &str) -> color_eyre::Result<Self> {
        Self::create(id)
    }

    fn destroy_bar(&self) -> color_eyre::Result<()> {
        self.destroy()
    }

    fn update_bar(
        &mut self,
        container_padding: i32,
        container: &mut Container,
        rect: &Rect,
    ) -> color_eyre::Result<()> {
        self.update(container_padding, container, rect)
    }
}

fn remove_monitor_stackbars<S: StackbarOps>(
    monitor_idx: usize,
    stackbars: &mut HashMap<String, S>,
    stackbars_monitors: &mut HashMap<String, usize>,
    keep_ids: Option<&[String]>,
) -> color_eyre::Result<()> {
    let mut to_remove = vec![];
    for (id, stackbar) in stackbars.iter() {
        let on_monitor = stackbars_monitors.get(id).copied().unwrap_or_default() == monitor_idx;
        let should_keep = keep_ids.is_some_and(|ids| ids.contains(id));
        if on_monitor && !should_keep {
            stackbar.destroy_bar()?;
            to_remove.push(id.clone());
        }
    }

    for id in &to_remove {
        stackbars.remove(id);
        stackbars_monitors.remove(id);
    }

    Ok(())
}

fn sync_stackbars_with<'a, S, I, Fg, Wr>(
    mode: StackbarMode,
    temporarily_disabled: bool,
    workspaces: I,
    stackbars: &mut HashMap<String, S>,
    stackbars_monitors: &mut HashMap<String, usize>,
    foreground_zoomed: Fg,
    window_rect: Wr,
) -> color_eyre::Result<()>
where
    S: StackbarOps,
    I: IntoIterator<Item = (usize, &'a mut Workspace)>,
    Fg: Fn() -> (isize, bool),
    Wr: Fn(isize) -> color_eyre::Result<Rect>,
{
    // If stackbars are disabled
    if matches!(mode, StackbarMode::Never) || temporarily_disabled {
        for stackbar in stackbars.values() {
            stackbar.destroy_bar()?;
        }

        stackbars.clear();
        stackbars_monitors.clear();
        return Ok(());
    }

    let (fg_hwnd, fg_is_zoomed) = foreground_zoomed();

    for (monitor_idx, ws) in workspaces {
        // Workspaces with tiling disabled don't have stackbars
        if !ws.tile {
            remove_monitor_stackbars(monitor_idx, stackbars, stackbars_monitors, None)?;
            continue;
        }

        let is_maximized = ws.maximized_window.is_some()
            || (fg_is_zoomed && fg_hwnd != 0 && ws.contains_window(fg_hwnd));

        // Handle the monocle container separately
        if ws.monocle_container.is_some() || is_maximized {
            // Destroy any stackbars associated with the focused workspace
            remove_monitor_stackbars(monitor_idx, stackbars, stackbars_monitors, None)?;
            continue;
        }

        // Destroy any stackbars not associated with the focused workspace
        let container_ids = ws
            .containers()
            .iter()
            .map(|c| c.id.clone())
            .collect::<Vec<_>>();

        remove_monitor_stackbars(
            monitor_idx,
            stackbars,
            stackbars_monitors,
            Some(&container_ids),
        )?;

        let container_padding = ws
            .container_padding
            .unwrap_or_else(|| DEFAULT_CONTAINER_PADDING.load_consume());

        'containers: for container in ws.containers_mut() {
            let focused_window = container.focused_window().copied();
            let should_add_stackbar =
                should_have_stackbar_for_mode(mode, container.windows().len())
                    && focused_window.is_some();

            if !should_add_stackbar {
                if let Some(stackbar) = stackbars.get(&container.id) {
                    stackbar.destroy_bar()?;
                }

                stackbars.remove(&container.id);
                stackbars_monitors.remove(&container.id);
                continue 'containers;
            }

            let Some(focused_window) = focused_window else {
                continue 'containers;
            };

            // Get the stackbar entry for this container from the map or create one
            let stackbar = match stackbars.entry(container.id.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    if let Ok(stackbar) = S::create_bar(&container.id) {
                        entry.insert(stackbar)
                    } else {
                        continue 'containers;
                    }
                }
            };

            stackbars_monitors.insert(container.id.clone(), monitor_idx);

            let rect = window_rect(focused_window.hwnd)?;

            stackbar.update_bar(container_padding, container, &rect)?;
        }
    }

    Ok(())
}

pub fn handle_notifications(wm: Arc<Mutex<WindowManager>>) -> color_eyre::Result<()> {
    tracing::info!("listening");

    let receiver = event_rx();

    for _ in receiver {
        let _busy = StackbarWorkerBusyGuard::acquire();
        let mut stackbars = STACKBAR_STATE.lock();
        let mut stackbars_monitors = STACKBARS_MONITORS.lock();

        // Check the wm state every time we receive a notification
        let mut state = wm.lock();

        let workspaces = state
            .monitors_mut()
            .iter_mut()
            .enumerate()
            .filter_map(|(monitor_idx, m)| m.focused_workspace_mut().map(|ws| (monitor_idx, ws)));

        let result = sync_stackbars_with(
            STACKBAR_MODE.load(),
            STACKBAR_TEMPORARILY_DISABLED.load(Ordering::SeqCst),
            workspaces,
            &mut stackbars,
            &mut stackbars_monitors,
            || {
                let hwnd = WindowsApi::foreground_window().unwrap_or_default();
                (hwnd, WindowsApi::is_zoomed(hwnd))
            },
            WindowsApi::window_rect,
        );
        HAS_ACTIVE_STACKBARS.store(!stackbars.is_empty(), Ordering::Release);
        result?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::Window;
    use color_eyre::eyre::eyre;

    #[derive(Debug, Default)]
    struct FakeStackbar {
        id: String,
        updates: usize,
    }

    impl StackbarOps for FakeStackbar {
        fn create_bar(id: &str) -> color_eyre::Result<Self> {
            Ok(Self {
                id: id.to_string(),
                updates: 0,
            })
        }

        fn destroy_bar(&self) -> color_eyre::Result<()> {
            let _ = &self.id;
            Ok(())
        }

        fn update_bar(
            &mut self,
            _container_padding: i32,
            _container: &mut Container,
            _rect: &Rect,
        ) -> color_eyre::Result<()> {
            self.updates += 1;
            Ok(())
        }
    }

    fn make_container(id: &str, hwnds: &[isize]) -> Container {
        let mut c = Container::default();
        c.id = id.to_string();
        for &hwnd in hwnds {
            c.windows_mut().push_back(Window::from(hwnd));
        }
        c
    }

    #[test]
    fn should_have_stackbar_always_is_false_for_empty_container() {
        let prev = STACKBAR_MODE.swap(StackbarMode::Always);
        let empty = should_have_stackbar(0);
        let single = should_have_stackbar(1);
        STACKBAR_MODE.store(prev);

        assert!(
            !empty,
            "empty container must never have a stackbar in Always mode"
        );
        assert!(
            single,
            "single-window container should have a stackbar in Always mode"
        );
    }

    #[test]
    fn always_mode_skips_empty_container_without_calling_window_rect_zero() {
        // Reproduces Ext04 NoStackbarError: StackbarMode::Always with an empty container
        let mut ws0 = Workspace::default();
        ws0.containers_mut().push_back(make_container("empty", &[]));
        ws0.containers_mut().push_back(make_container("c1", &[101]));

        let mut stackbars: HashMap<String, FakeStackbar> = HashMap::new();
        let mut stackbars_monitors: HashMap<String, usize> = HashMap::new();

        let result = sync_stackbars_with(
            StackbarMode::Always,
            false,
            [(0, &mut ws0)],
            &mut stackbars,
            &mut stackbars_monitors,
            || (0, false),
            |hwnd| {
                if hwnd == 0 {
                    Err(eyre!("window_rect(0) called for empty container"))
                } else {
                    Ok(Rect::default())
                }
            },
        );

        assert!(result.is_ok(), "unexpected error: {result:?}");
        assert!(!stackbars.contains_key("empty"));
        assert!(!stackbars_monitors.contains_key("empty"));
        assert!(stackbars.contains_key("c1"));
        assert_eq!(stackbars_monitors.get("c1"), Some(&0));
    }

    #[test]
    fn monocle_on_monitor_0_does_not_skip_monitor_1_stackbar() {
        // Reproduces Ext04 StackbarSyncedM2: Monitor 0 in monocle must not abort Monitor 1 sync
        let mut ws0 = Workspace {
            monocle_container: Some(make_container("m0-monocle", &[10])),
            ..Workspace::default()
        };

        let mut ws1 = Workspace::default();
        ws1.containers_mut()
            .push_back(make_container("m1-stack", &[20, 21]));

        let mut stackbars: HashMap<String, FakeStackbar> = HashMap::new();
        let mut stackbars_monitors: HashMap<String, usize> = HashMap::new();
        stackbars.insert(
            "m0-old".to_string(),
            FakeStackbar {
                id: "m0-old".to_string(),
                updates: 0,
            },
        );
        stackbars_monitors.insert("m0-old".to_string(), 0);

        sync_stackbars_with(
            StackbarMode::OnStack,
            false,
            [(0, &mut ws0), (1, &mut ws1)],
            &mut stackbars,
            &mut stackbars_monitors,
            || (0, false),
            |_| Ok(Rect::default()),
        )
        .expect("sync should succeed");

        assert!(!stackbars.contains_key("m0-old"));
        assert!(!stackbars_monitors.contains_key("m0-old"));
        assert!(stackbars.contains_key("m1-stack"));
        assert_eq!(stackbars_monitors.get("m1-stack"), Some(&1));
    }

    #[test]
    fn untiled_monitor_0_does_not_skip_monitor_1_stackbar() {
        let mut ws0 = Workspace {
            tile: false,
            ..Workspace::default()
        };
        let mut ws1 = Workspace::default();
        ws1.containers_mut()
            .push_back(make_container("m1-stack", &[30, 31]));

        let mut stackbars: HashMap<String, FakeStackbar> = HashMap::new();
        let mut stackbars_monitors: HashMap<String, usize> = HashMap::new();
        stackbars.insert(
            "m0-old".to_string(),
            FakeStackbar {
                id: "m0-old".to_string(),
                updates: 0,
            },
        );
        stackbars_monitors.insert("m0-old".to_string(), 0);

        sync_stackbars_with(
            StackbarMode::OnStack,
            false,
            [(0, &mut ws0), (1, &mut ws1)],
            &mut stackbars,
            &mut stackbars_monitors,
            || (0, false),
            |_| Ok(Rect::default()),
        )
        .expect("sync should succeed");

        assert!(!stackbars.contains_key("m0-old"));
        assert!(!stackbars_monitors.contains_key("m0-old"));
        assert!(stackbars.contains_key("m1-stack"));
        assert_eq!(stackbars_monitors.get("m1-stack"), Some(&1));
    }

    #[test]
    fn maximized_window_on_monitor_0_does_not_clobber_monitor_1_stackbar() {
        let mut ws0 = Workspace {
            maximized_window: Some(Window::from(40)),
            ..Workspace::default()
        };

        let mut ws1 = Workspace::default();
        ws1.containers_mut()
            .push_back(make_container("m1-stack", &[50, 51]));

        let mut stackbars: HashMap<String, FakeStackbar> = HashMap::new();
        let mut stackbars_monitors: HashMap<String, usize> = HashMap::new();
        stackbars.insert(
            "m0-old".to_string(),
            FakeStackbar {
                id: "m0-old".to_string(),
                updates: 0,
            },
        );
        stackbars_monitors.insert("m0-old".to_string(), 0);

        // Foreground window is the zoomed window 40 on Monitor 0
        sync_stackbars_with(
            StackbarMode::OnStack,
            false,
            [(0, &mut ws0), (1, &mut ws1)],
            &mut stackbars,
            &mut stackbars_monitors,
            || (40, true),
            |_| Ok(Rect::default()),
        )
        .expect("sync should succeed");

        assert!(!stackbars.contains_key("m0-old"));
        assert!(!stackbars_monitors.contains_key("m0-old"));
        assert!(stackbars.contains_key("m1-stack"));
        assert_eq!(stackbars_monitors.get("m1-stack"), Some(&1));
    }
}
