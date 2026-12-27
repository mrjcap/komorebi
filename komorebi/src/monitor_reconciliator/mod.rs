#![deny(clippy::unwrap_used, clippy::expect_used)]

use crate::DISPLAY_INDEX_PREFERENCES;
use crate::DUPLICATE_MONITOR_SERIAL_IDS;
use crate::Notification;
use crate::NotificationEvent;
use crate::WORKSPACE_MATCHING_RULES;
use crate::WindowManager;
use crate::WindowsApi;
use crate::border_manager;
use crate::config_generation::WorkspaceMatchingRule;
use crate::core::Rect;
use crate::monitor;
use crate::monitor::Monitor;
use crate::monitor_reconciliator::hidden::Hidden;
use crate::notify_subscribers;
use crate::state::State;
use crate::workspace::Workspace;
use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use crossbeam_utils::atomic::AtomicConsume;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

pub mod hidden;

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "type", content = "content")]
pub enum MonitorNotification {
    ResolutionScalingChanged,
    WorkAreaChanged,
    DisplayConnectionChange,
    EnteringSuspendedState,
    ResumingFromSuspendedState,
    SessionLocked,
    SessionUnlocked,
}

static ACTIVE: AtomicBool = AtomicBool::new(true);
static SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
static SYSTEM_SUSPENDED: AtomicBool = AtomicBool::new(false);

/// Timestamp (epoch millis) of the last DisplayConnectionChange notification.
/// Used to suppress OS-initiated window minimizes during transient display events.
static LAST_DISPLAY_CHANGE_TIMESTAMP: AtomicI64 = AtomicI64::new(0);

static CHANNEL: OnceLock<(Sender<MonitorNotification>, Receiver<MonitorNotification>)> =
    OnceLock::new();

static MONITOR_CACHE: OnceLock<Mutex<HashMap<String, Monitor>>> = OnceLock::new();

pub fn channel() -> &'static (Sender<MonitorNotification>, Receiver<MonitorNotification>) {
    CHANNEL.get_or_init(|| crossbeam_channel::bounded(20))
}

fn event_tx() -> Sender<MonitorNotification> {
    channel().0.clone()
}

fn event_rx() -> Receiver<MonitorNotification> {
    channel().1.clone()
}

pub fn send_notification(notification: MonitorNotification) {
    if matches!(
        notification,
        MonitorNotification::DisplayConnectionChange
            | MonitorNotification::ResumingFromSuspendedState
            | MonitorNotification::SessionUnlocked
    ) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        LAST_DISPLAY_CHANGE_TIMESTAMP.store(now, Ordering::SeqCst);
    }

    if event_tx().try_send(notification).is_err() {
        tracing::warn!("channel is full; dropping notification")
    }
}

/// Returns true if a display connection change event was received within the
/// last `grace_period` duration. This is used by the event processor to avoid
/// treating OS-initiated minimizes (caused by transient monitor disconnects)
/// as user-initiated minimizes.
pub fn display_change_in_progress(grace_period: std::time::Duration) -> bool {
    let last = LAST_DISPLAY_CHANGE_TIMESTAMP.load(Ordering::SeqCst);
    if last == 0 {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    (now - last) < grace_period.as_millis() as i64
}

pub fn insert_in_monitor_cache(serial_or_device_id: &str, monitor: Monitor) {
    let dip = DISPLAY_INDEX_PREFERENCES.read();
    let preferred_id = preferred_cache_id(&dip, &monitor, serial_or_device_id);
    let mut monitor_cache = MONITOR_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock();

    monitor_cache.insert(preferred_id, monitor);
}

pub fn attached_display_devices<F, I>(display_provider: F) -> color_eyre::Result<Vec<Monitor>>
where
    F: Fn() -> I + Copy,
    I: Iterator<Item = Result<win32_display_data::Device, win32_display_data::Error>>,
{
    let mut attempts = 0;

    let (displays, errors) = loop {
        let (displays, errors): (Vec<_>, Vec<_>) = display_provider().partition(Result::is_ok);

        if errors.is_empty() {
            break (displays, errors);
        }

        for err in &errors {
            if let Err(e) = err {
                tracing::warn!(
                    "enumerating display in reconciliator (attempt {}): {:?}",
                    attempts + 1,
                    e
                );
            }
        }

        if attempts < 5 {
            attempts += 1;
            std::thread::sleep(std::time::Duration::from_millis(150));
            continue;
        }

        break (displays, errors);
    };

    if !errors.is_empty() {
        return Err(color_eyre::eyre::eyre!(
            "could not successfully enumerate all displays"
        ));
    }

    let all_displays = displays.into_iter().map(Result::unwrap).collect::<Vec<_>>();

    let mut serial_id_map = HashMap::new();

    for d in &all_displays {
        if let Some(id) = &d.serial_number_id {
            *serial_id_map.entry(id.clone()).or_insert(0) += 1;
        }
    }

    for d in &all_displays {
        if let Some(id) = &d.serial_number_id
            && serial_id_map.get(id).copied().unwrap_or_default() > 1
        {
            let mut dupes = DUPLICATE_MONITOR_SERIAL_IDS.write();
            if !dupes.contains(id) {
                (*dupes).push(id.clone());
            }
        }
    }

    Ok(all_displays
        .into_iter()
        .map(|mut display| {
            let path = display.device_path;

            let (device, device_id) = if path.is_empty() {
                (String::from("UNKNOWN"), String::from("UNKNOWN"))
            } else {
                let mut split: Vec<_> = path.split('#').collect();
                split.remove(0);
                split.remove(split.len() - 1);
                let device = split[0].to_string();
                let device_id = split.join("-");
                (device, device_id)
            };

            let name = display.device_name.trim_start_matches(r"\\.\").to_string();
            let name = name.split('\\').collect::<Vec<_>>()[0].to_string();

            if let Some(id) = &display.serial_number_id {
                let dupes = DUPLICATE_MONITOR_SERIAL_IDS.read();
                if dupes.contains(id) {
                    display.serial_number_id = None;
                }
            }

            monitor::new(
                display.hmonitor,
                display.size.into(),
                display.work_area_size.into(),
                name,
                device,
                device_id,
                display.serial_number_id,
            )
        })
        .collect::<Vec<_>>())
}

pub fn listen_for_notifications(wm: Arc<Mutex<WindowManager>>) -> color_eyre::Result<()> {
    #[allow(clippy::expect_used)]
    Hidden::create("komorebi-hidden")?;

    tracing::info!("created hidden window to listen for monitor-related events");

    std::thread::spawn(move || {
        loop {
            match handle_notifications(wm.clone(), win32_display_data::connected_displays_all) {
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

    Ok(())
}

pub fn handle_notifications<F, I>(
    wm: Arc<Mutex<WindowManager>>,
    display_provider: F,
) -> color_eyre::Result<()>
where
    F: Fn() -> I + Copy,
    I: Iterator<Item = Result<win32_display_data::Device, win32_display_data::Error>>,
{
    tracing::info!("listening");

    let receiver = event_rx();

    'receiver: for notification in receiver {
        match evaluate_pause_gate(&SESSION_LOCKED, &SYSTEM_SUSPENDED, &ACTIVE, notification) {
            NotificationAction::Skip => {
                tracing::debug!(
                    "reconciliator is paused, ignoring notification: {:?}",
                    notification
                );
                continue 'receiver;
            }
            NotificationAction::Process { reactivated } => {
                if reactivated {
                    tracing::debug!(
                        "reactivating reconciliator - system has resumed from suspended state and session is unlocked"
                    );
                    border_manager::send_notification(None);
                }
            }
        }

        // Keep reference to Arc for potential re-locking
        let wm_arc = Arc::clone(&wm);
        let mut wm = wm.lock();

        let initial_state = State::from(wm.as_ref());

        match notification {
            MonitorNotification::EnteringSuspendedState | MonitorNotification::SessionLocked => {
                tracing::debug!(
                    "deactivating reconciliator until system resumes from suspended state and session is unlocked"
                );
            }
            MonitorNotification::WorkAreaChanged => {
                tracing::debug!("handling work area changed notification");
                let offset = wm.work_area_offset;
                for monitor in wm.monitors_mut() {
                    let mut should_update = false;

                    // Update work areas as necessary
                    if let Ok(reference) = WindowsApi::monitor(monitor.id)
                        && reference.work_area_size != monitor.work_area_size
                    {
                        monitor.work_area_size = Rect {
                            left: reference.work_area_size.left,
                            top: reference.work_area_size.top,
                            right: reference.work_area_size.right,
                            bottom: reference.work_area_size.bottom,
                        };

                        should_update = true;
                    }

                    if should_update {
                        tracing::info!("updated work area for {}", monitor.device_id);
                        monitor.update_focused_workspace(offset)?;
                        border_manager::send_notification(None);
                    } else {
                        tracing::debug!(
                            "work areas match, reconciliation not required for {}",
                            monitor.device_id
                        );
                    }
                }
            }
            MonitorNotification::ResolutionScalingChanged => {
                tracing::debug!("handling resolution/scaling changed notification");
                let offset = wm.work_area_offset;
                for monitor in wm.monitors_mut() {
                    let mut should_update = false;

                    // Update sizes and work areas as necessary
                    if let Ok(reference) = WindowsApi::monitor(monitor.id) {
                        if reference.work_area_size != monitor.work_area_size {
                            monitor.work_area_size = Rect {
                                left: reference.work_area_size.left,
                                top: reference.work_area_size.top,
                                right: reference.work_area_size.right,
                                bottom: reference.work_area_size.bottom,
                            };

                            should_update = true;
                        }

                        if reference.size != monitor.size {
                            monitor.size = Rect {
                                left: reference.size.left,
                                top: reference.size.top,
                                right: reference.size.right,
                                bottom: reference.size.bottom,
                            };

                            should_update = true;
                        }
                    }

                    if should_update {
                        tracing::info!(
                            "updated monitor resolution/scaling for {}",
                            monitor.device_id
                        );

                        monitor.update_focused_workspace(offset)?;
                        border_manager::send_notification(None);
                    } else {
                        tracing::debug!(
                            "resolutions match, reconciliation not required for {}",
                            monitor.device_id
                        );
                    }
                }
            }
            // this is handled above if the reconciliator is paused but we should still check if
            // there were any changes to the connected monitors while the system was
            // suspended/locked.
            MonitorNotification::ResumingFromSuspendedState
            | MonitorNotification::SessionUnlocked
            | MonitorNotification::DisplayConnectionChange => {
                tracing::debug!("handling display connection change notification");
                let mut monitor_cache = MONITOR_CACHE
                    .get_or_init(|| Mutex::new(HashMap::new()))
                    .lock();

                let initial_monitor_count = wm.monitors().len();

                // Get the currently attached display devices
                let attached_devices = attached_display_devices(display_provider)?;

                // Make sure that in our state any attached displays have the latest Win32 data
                for monitor in wm.monitors_mut() {
                    for attached in &attached_devices {
                        if same_display(attached, monitor) {
                            monitor.id = attached.id;
                            monitor.device = attached.device.clone();
                            monitor.device_id = attached.device_id.clone();
                            monitor.serial_number_id = attached.serial_number_id.clone();
                            monitor.name = attached.name.clone();
                            monitor.size = attached.size;
                            monitor.work_area_size = attached.work_area_size;
                        }
                    }
                }

                if !needs_reconciliation(wm.monitors(), &attached_devices) {
                    tracing::debug!("monitors match, reconciliation not required");
                    drop(wm);
                    continue 'receiver;
                }

                if attached_devices.is_empty() {
                    tracing::debug!(
                        "no devices found, skipping reconciliation to avoid breaking state"
                    );
                    drop(wm);
                    continue 'receiver;
                }

                // Handle potential monitor removal with verification
                let pre_sleep_monitors = snapshot_monitor_identities(wm.monitors());
                let attached_devices = if initial_monitor_count > attached_devices.len()
                    || !disconnected_monitor_indices(wm.monitors(), &attached_devices).is_empty()
                {
                    tracing::info!(
                        "potential monitor removal detected ({initial_monitor_count} vs {}), verifying in 3s",
                        attached_devices.len()
                    );

                    // Release locks before waiting
                    drop(wm);
                    drop(monitor_cache);

                    // Wait 3 seconds for display state to stabilize
                    std::thread::sleep(std::time::Duration::from_secs(3));

                    if SESSION_LOCKED.load_consume() || SYSTEM_SUSPENDED.load_consume() {
                        tracing::debug!(
                            "reconciliator paused during 3s removal verification sleep, aborting"
                        );
                        continue 'receiver;
                    }

                    // Re-query the Win32 display APIs
                    let re_queried_devices = match attached_display_devices(display_provider) {
                        Ok(devices) => devices,
                        Err(e) => {
                            tracing::error!("failed to re-query display devices: {}", e);
                            continue 'receiver;
                        }
                    };

                    tracing::debug!(
                        "after verification: wm had {} monitors, initial query found {}, re-query found {}",
                        initial_monitor_count,
                        attached_devices.len(),
                        re_queried_devices.len()
                    );

                    // Verify by display identity, not just count, so swapping monitors
                    // during the 3s sleep is never misclassified as transient.
                    match classify_removal_verification_by_identity(
                        &pre_sleep_monitors,
                        &re_queried_devices,
                    ) {
                        RemovalVerificationOutcome::SkipEmpty => {
                            tracing::debug!(
                                "no devices found after verification, skipping reconciliation to avoid breaking state"
                            );
                            continue 'receiver;
                        }
                        RemovalVerificationOutcome::Transient => {
                            tracing::info!(
                                "monitor removal was transient (spurious event), attempting state restoration. Initial: {}, Re-queried: {}",
                                initial_monitor_count,
                                re_queried_devices.len()
                            );

                            // Re-acquire locks for state restoration
                            wm = wm_arc.lock();

                            // Update Win32 data for all monitors
                            for monitor in wm.monitors_mut() {
                                for attached in &re_queried_devices {
                                    if same_display(attached, monitor) {
                                        monitor.id = attached.id;
                                        monitor.device = attached.device.clone();
                                        monitor.device_id = attached.device_id.clone();
                                        monitor.serial_number_id =
                                            attached.serial_number_id.clone();
                                        monitor.name = attached.name.clone();
                                        monitor.size = attached.size;
                                        monitor.work_area_size = attached.work_area_size;
                                    }
                                }
                            }

                            // Try to restore windows that might have been minimized
                            let offset = wm.work_area_offset;
                            for monitor in wm.monitors_mut() {
                                let focused_workspace_idx = monitor.focused_workspace_idx();

                                for (idx, workspace) in
                                    monitor.workspaces_mut().iter_mut().enumerate()
                                {
                                    let is_focused_workspace = idx == focused_workspace_idx;

                                    if is_focused_workspace {
                                        // Restore containers
                                        for container in workspace.containers_mut() {
                                            if let Some(window) = container.focused_window()
                                                && WindowsApi::is_window(window.hwnd)
                                            {
                                                tracing::debug!(
                                                    "restoring window after transient removal: {}",
                                                    window.hwnd
                                                );
                                                WindowsApi::restore_window(window.hwnd);
                                            } else if let Some(window) = container.focused_window()
                                            {
                                                tracing::debug!(
                                                    "skipping restore of invalid window: {}",
                                                    window.hwnd
                                                );
                                            }
                                        }

                                        // Restore maximized window
                                        if let Some(window) = &workspace.maximized_window
                                            && WindowsApi::is_window(window.hwnd)
                                        {
                                            WindowsApi::restore_window(window.hwnd);
                                        }

                                        // Restore monocle container
                                        if let Some(container) = &workspace.monocle_container
                                            && let Some(window) = container.focused_window()
                                            && WindowsApi::is_window(window.hwnd)
                                        {
                                            WindowsApi::restore_window(window.hwnd);
                                        }

                                        // Restore floating windows
                                        for window in workspace.floating_windows() {
                                            if WindowsApi::is_window(window.hwnd) {
                                                WindowsApi::restore_window(window.hwnd);
                                            }
                                        }
                                    }
                                }

                                monitor.update_focused_workspace(offset)?;
                            }

                            border_manager::send_notification(None);
                            continue 'receiver;
                        }
                        RemovalVerificationOutcome::ConfirmRemoval => {}
                    }

                    // If monitors are still missing, proceed with actual removal logic
                    tracing::info!(
                        "verified monitor removal ({initial_monitor_count} vs {}), removing disconnected monitors",
                        re_queried_devices.len()
                    );

                    // Re-acquire locks for removal processing
                    wm = wm_arc.lock();
                    monitor_cache = MONITOR_CACHE
                        .get_or_init(|| Mutex::new(HashMap::new()))
                        .lock();

                    // Make sure that in our state any attached displays have the latest Win32 data
                    // We must do this again because we dropped the lock and are working with new data
                    for monitor in wm.monitors_mut() {
                        for attached in &re_queried_devices {
                            if same_display(attached, monitor) {
                                monitor.id = attached.id;
                                monitor.device = attached.device.clone();
                                monitor.device_id = attached.device_id.clone();
                                monitor.serial_number_id = attached.serial_number_id.clone();
                                monitor.name = attached.name.clone();
                                monitor.size = attached.size;
                                monitor.work_area_size = attached.work_area_size;
                            }
                        }
                    }

                    // Use re-queried devices for remaining logic
                    re_queried_devices
                } else {
                    attached_devices
                };

                // Collect the monitors in our state which aren't among the current attached
                // displays; these are the monitors that have been removed
                let newly_removed_displays =
                    disconnected_monitor_indices(wm.monitors(), &attached_devices);

                if !newly_removed_displays.is_empty() {
                    tracing::info!("removing disconnected monitors");

                    for (m_idx, m) in wm.monitors().iter().enumerate() {
                        if newly_removed_displays.contains(&m_idx) {
                            let id = m
                                .serial_number_id
                                .as_ref()
                                .map_or(m.device_id.clone(), |sn| sn.clone());

                            let focused_workspace_idx = m.focused_workspace_idx();

                            for (idx, workspace) in m.workspaces().iter().enumerate() {
                                let is_focused_workspace = idx == focused_workspace_idx;
                                let focused_container_idx = workspace.focused_container_idx();
                                for (c_idx, container) in workspace.containers().iter().enumerate()
                                {
                                    let focused_window_idx = container.focused_window_idx();
                                    for (w_idx, window) in container.windows().iter().enumerate() {
                                        if is_focused_workspace
                                            && c_idx == focused_container_idx
                                            && w_idx == focused_window_idx
                                        {
                                            // Minimize the focused window since Windows might try
                                            // to move it to another monitor if it was focused.
                                            if window.is_focused() {
                                                window.minimize();
                                            }
                                        }
                                    }
                                }

                                if let Some(maximized) = &workspace.maximized_window {
                                    // Minimize the focused window since Windows might try
                                    // to move it to another monitor if it was focused.
                                    if maximized.is_focused() {
                                        maximized.minimize();
                                    }
                                }

                                if let Some(container) = &workspace.monocle_container
                                    && let Some(window) = container.focused_window()
                                {
                                    // Minimize the focused window since Windows might try
                                    // to move it to another monitor if it was focused.
                                    if window.is_focused() {
                                        window.minimize();
                                    }
                                }

                                for window in workspace.floating_windows() {
                                    // Minimize the focused window since Windows might try
                                    // to move it to another monitor if it was focused.
                                    if window.is_focused() {
                                        window.minimize();
                                    }
                                }
                            }

                            // Let's add their state to the cache for later, make sure to use what
                            // the user set as preference as the id. Preserve any previously cached
                            // `workspace_config` if a live workspace lacks one so reconnect never
                            // loses static workspace rules.
                            let dip = DISPLAY_INDEX_PREFERENCES.read();
                            let preferred_id = preferred_cache_id(&dip, m, &id);
                            cache_disconnected_monitor(&mut monitor_cache, preferred_id, m);
                        }
                    }

                    // Remove any workspace_rules for disconnected monitors and reindex remaining ones
                    {
                        let mut workspace_rules = WORKSPACE_MATCHING_RULES.lock();
                        reconcile_workspace_matching_rules(
                            &mut workspace_rules,
                            &newly_removed_displays,
                        );
                    }

                    let pre_removal_monitors = snapshot_monitor_identities(wm.monitors());
                    let pre_removal_focused_idx = wm.focused_monitor_idx();

                    finalize_monitor_removal_state(&mut wm, &newly_removed_displays);

                    if let Some(remapped_idx) = remap_focused_monitor_index(
                        &pre_removal_monitors,
                        pre_removal_focused_idx,
                        wm.monitors(),
                    ) {
                        wm.focus_monitor(remapped_idx)?;
                    } else {
                        clamp_focused_monitor_after_removal(&mut wm)?;
                    }

                    let post_removal_monitor_count = wm.monitors().len();

                    let offset = wm.work_area_offset;

                    for monitor in wm.monitors_mut() {
                        // If we have lost a monitor, update everything to filter out any jank
                        if initial_monitor_count != post_removal_monitor_count {
                            monitor.update_focused_workspace(offset)?;
                        }
                    }
                }

                let post_removal_monitor_count = wm.monitors().len();

                // This is the list of device ids after we have removed detached displays. We can
                // keep this with just the device_ids without the serial numbers since this is used
                // only to check which one is the newly added monitor below if there is a new
                // monitor. Everything done after with said new monitor will again consider both
                // serial number and device ids.
                let post_removal_device_ids = wm
                    .monitors()
                    .iter()
                    .map(|m| &m.device_id)
                    .cloned()
                    .collect::<Vec<_>>();
                let post_removal_monitors = snapshot_monitor_identities(wm.monitors());
                let pre_addition_focused_idx = wm.focused_monitor_idx();
                let pre_addition_focused_workspace_idx = wm.focused_workspace_idx().ok();

                // Check for and add any new monitors that may have been plugged in
                // Monitor and display index preferences get applied in this function
                WindowsApi::load_monitor_information(&mut wm)?;

                let post_addition_monitor_count = wm.monitors().len();

                if post_addition_monitor_count > post_removal_monitor_count {
                    tracing::info!(
                        "monitor count mismatch ({post_removal_monitor_count} vs {post_addition_monitor_count}), adding connected monitors",
                    );

                    {
                        let mut workspace_rules = WORKSPACE_MATCHING_RULES.lock();
                        reindex_workspace_matching_rules_after_addition(
                            &mut workspace_rules,
                            &post_removal_monitors,
                            wm.monitors(),
                        );
                    }

                    let known_hwnds = wm.known_hwnds.clone();
                    let offset = wm.work_area_offset;
                    let mouse_follows_focus = wm.mouse_follows_focus;
                    let remapped_focused_monitor_idx = remap_focused_monitor_index(
                        &post_removal_monitors,
                        pre_addition_focused_idx,
                        wm.monitors(),
                    );
                    let had_surviving_focus =
                        !post_removal_monitors.is_empty() && remapped_focused_monitor_idx.is_some();
                    let focused_monitor_idx =
                        remapped_focused_monitor_idx.unwrap_or_else(|| wm.focused_monitor_idx());

                    // Look in the updated state for new monitors
                    for (i, m) in wm.monitors_mut().iter_mut().enumerate() {
                        let device_id = &m.device_id;
                        // We identify a new monitor when we encounter a new device id
                        if !post_removal_device_ids.contains(device_id) {
                            let mut cache_hit = false;
                            let mut cached_id = String::new();
                            // Check if that device id exists in the cache for this session
                            if let Some((id, cached)) = monitor_cache.get_key_value(device_id).or(m
                                .serial_number_id
                                .as_ref()
                                .and_then(|sn| monitor_cache.get_key_value(sn)))
                            {
                                cache_hit = true;
                                cached_id = id.clone();

                                tracing::info!(
                                    "found monitor and workspace configuration for {id} in the monitor cache, applying"
                                );

                                // If it does, update the cached monitor info with the new one and
                                // load the cached monitor removing any window that has since been
                                // closed or moved to another workspace
                                *m = Monitor {
                                    // Data that should be the one just read from `win32-display-data`
                                    id: m.id,
                                    name: m.name.clone(),
                                    device: m.device.clone(),
                                    device_id: m.device_id.clone(),
                                    serial_number_id: m.serial_number_id.clone(),
                                    size: m.size,
                                    work_area_size: m.work_area_size,

                                    // The rest should come from the cached monitor
                                    work_area_offset: cached.work_area_offset,
                                    window_based_work_area_offset: cached
                                        .window_based_work_area_offset,
                                    window_based_work_area_offset_limit: cached
                                        .window_based_work_area_offset_limit,
                                    workspaces: cached.workspaces.clone(),
                                    last_focused_workspace: cached.last_focused_workspace,
                                    workspace_names: cached.workspace_names.clone(),
                                    container_padding: cached.container_padding,
                                    workspace_padding: cached.workspace_padding,
                                    wallpaper: cached.wallpaper.clone(),
                                    floating_layer_behaviour: cached.floating_layer_behaviour,
                                };

                                let focused_workspace_idx = m.focused_workspace_idx();

                                for (j, workspace) in m.workspaces_mut().iter_mut().enumerate() {
                                    // If this is the focused workspace we need to show (restore) all
                                    // windows that were visible since they were probably minimized by
                                    // Windows.
                                    let is_focused_workspace = j == focused_workspace_idx;
                                    let focused_container_idx = workspace.focused_container_idx();

                                    let mut empty_containers = Vec::new();
                                    for (idx, container) in
                                        workspace.containers_mut().iter_mut().enumerate()
                                    {
                                        container.windows_mut().retain(|window| {
                                            window.exe().is_ok()
                                                && !known_hwnds.contains_key(&window.hwnd)
                                        });

                                        if container.windows().is_empty() {
                                            empty_containers.push(idx);
                                        }

                                        if is_focused_workspace {
                                            if let Some(window) = container.focused_window()
                                                && WindowsApi::is_window(window.hwnd)
                                            {
                                                tracing::debug!(
                                                    "restoring window: {}",
                                                    window.hwnd
                                                );
                                                WindowsApi::restore_window(window.hwnd);
                                            } else {
                                                // If the focused window was moved or removed by
                                                // the user after the disconnect then focus the
                                                // first window and show that one
                                                container.focus_window(0);

                                                if let Some(window) = container.focused_window()
                                                    && WindowsApi::is_window(window.hwnd)
                                                {
                                                    WindowsApi::restore_window(window.hwnd);
                                                }
                                            }
                                        }
                                    }

                                    // Remove empty containers
                                    remove_empty_containers(
                                        workspace,
                                        empty_containers,
                                        focused_container_idx,
                                    );

                                    if let Some(window) = &workspace.maximized_window {
                                        if window.exe().is_err()
                                            || known_hwnds.contains_key(&window.hwnd)
                                        {
                                            workspace.maximized_window = None;
                                        } else if is_focused_workspace
                                            && WindowsApi::is_window(window.hwnd)
                                        {
                                            WindowsApi::restore_window(window.hwnd);
                                        }
                                    }

                                    if let Some(container) = &mut workspace.monocle_container {
                                        container.windows_mut().retain(|window| {
                                            window.exe().is_ok()
                                                && !known_hwnds.contains_key(&window.hwnd)
                                        });

                                        if container.windows().is_empty() {
                                            workspace.monocle_container = None;
                                        } else if is_focused_workspace {
                                            if let Some(window) = container.focused_window()
                                                && WindowsApi::is_window(window.hwnd)
                                            {
                                                WindowsApi::restore_window(window.hwnd);
                                            } else {
                                                // If the focused window was moved or removed by
                                                // the user after the disconnect then focus the
                                                // first window and show that one
                                                container.focus_window(0);

                                                if let Some(window) = container.focused_window()
                                                    && WindowsApi::is_window(window.hwnd)
                                                {
                                                    WindowsApi::restore_window(window.hwnd);
                                                }
                                            }
                                        }
                                    }

                                    workspace.floating_windows_mut().retain(|window| {
                                        window.exe().is_ok()
                                            && !known_hwnds.contains_key(&window.hwnd)
                                    });

                                    if is_focused_workspace {
                                        for window in workspace.floating_windows() {
                                            if WindowsApi::is_window(window.hwnd) {
                                                WindowsApi::restore_window(window.hwnd);
                                            }
                                        }
                                    }

                                    // Apply workspace rules (deduplicated so repeated reconnects
                                    // never accumulate duplicate rules)
                                    let mut workspace_matching_rules =
                                        WORKSPACE_MATCHING_RULES.lock();
                                    restore_workspace_rules_for_slot(
                                        &mut workspace_matching_rules,
                                        i,
                                        j,
                                        workspace,
                                    );
                                }

                                // Restore windows from new monitor and update the focused
                                // workspace
                                m.load_focused_workspace(mouse_follows_focus)?;
                                m.update_focused_workspace(offset)?;
                            }

                            // Entries in the cache should only be used once; remove the entry there was a cache hit
                            if cache_hit && !cached_id.is_empty() {
                                monitor_cache.remove(&cached_id);
                            }
                        }
                    }

                    wm.update_known_hwnds();

                    // Refocus the previously focused monitor (remapped by identity) since
                    // adding/hydrating monitors above might have shifted indices or stolen focus.
                    wm.focus_monitor(focused_monitor_idx)?;
                    if had_surviving_focus
                        && let Some(focused_workspace_idx) = pre_addition_focused_workspace_idx
                    {
                        wm.focus_workspace(focused_workspace_idx)?;
                    } else if let Ok(restored_ws_idx) = wm.focused_workspace_idx() {
                        wm.focus_workspace(restored_ws_idx)?;
                    }
                }

                let final_count = wm.monitors().len();

                if post_removal_monitor_count != final_count {
                    wm.retile_all(true)?;
                    // Second retile to fix DPI/resolution related jank
                    wm.retile_all(true)?;
                    // Border updates to fix DPI/resolution related jank
                    border_manager::send_notification(None);
                }
            }
        }

        notify_subscribers(
            Notification {
                event: NotificationEvent::Monitor(notification),
                state: wm.as_ref().into(),
            },
            initial_state.has_been_modified(&wm),
        )?;
    }

    Ok(())
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum NotificationAction {
    Skip,
    Process { reactivated: bool },
}

#[allow(dead_code)]
fn evaluate_active_gate(
    active: &AtomicBool,
    notification: MonitorNotification,
) -> NotificationAction {
    if !active.load_consume() {
        if matches!(
            notification,
            MonitorNotification::ResumingFromSuspendedState | MonitorNotification::SessionUnlocked
        ) {
            active.store(true, Ordering::SeqCst);
            return NotificationAction::Process { reactivated: true };
        }
        return NotificationAction::Skip;
    }

    NotificationAction::Process { reactivated: false }
}

fn evaluate_pause_gate(
    session_locked: &AtomicBool,
    system_suspended: &AtomicBool,
    active: &AtomicBool,
    notification: MonitorNotification,
) -> NotificationAction {
    let was_paused = session_locked.load_consume() || system_suspended.load_consume();

    match notification {
        MonitorNotification::SessionLocked => {
            session_locked.store(true, Ordering::SeqCst);
            active.store(false, Ordering::SeqCst);
            return NotificationAction::Skip;
        }
        MonitorNotification::EnteringSuspendedState => {
            system_suspended.store(true, Ordering::SeqCst);
            active.store(false, Ordering::SeqCst);
            return NotificationAction::Skip;
        }
        MonitorNotification::SessionUnlocked => {
            session_locked.store(false, Ordering::SeqCst);
        }
        MonitorNotification::ResumingFromSuspendedState => {
            system_suspended.store(false, Ordering::SeqCst);
        }
        _ => {}
    }

    let now_paused = session_locked.load_consume() || system_suspended.load_consume();
    active.store(!now_paused, Ordering::SeqCst);

    if now_paused {
        NotificationAction::Skip
    } else {
        NotificationAction::Process {
            reactivated: was_paused,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum RemovalVerificationOutcome {
    Transient,
    SkipEmpty,
    ConfirmRemoval,
}

#[allow(dead_code)]
fn classify_removal_verification(
    initial_monitor_count: usize,
    re_queried_devices_len: usize,
) -> RemovalVerificationOutcome {
    if re_queried_devices_len == 0 {
        RemovalVerificationOutcome::SkipEmpty
    } else if re_queried_devices_len >= initial_monitor_count {
        RemovalVerificationOutcome::Transient
    } else {
        RemovalVerificationOutcome::ConfirmRemoval
    }
}

fn classify_removal_verification_by_identity(
    expected_devices: &[(isize, String, String)],
    re_queried_devices: &[Monitor],
) -> RemovalVerificationOutcome {
    if re_queried_devices.is_empty() {
        return RemovalVerificationOutcome::SkipEmpty;
    }

    let all_present = expected_devices.iter().all(|(id, device_id, name)| {
        re_queried_devices.iter().any(|attached| {
            attached.id == *id
                || same_device((&attached.device_id, &attached.name), (device_id, name))
        })
    });

    if all_present {
        RemovalVerificationOutcome::Transient
    } else {
        RemovalVerificationOutcome::ConfirmRemoval
    }
}

fn remap_focused_monitor_index(
    prev_monitors: &[(isize, String, String)],
    prev_focused_idx: usize,
    new_monitors: &std::collections::VecDeque<Monitor>,
) -> Option<usize> {
    if new_monitors.is_empty() {
        return None;
    }

    if let Some((old_id, old_device_id, old_name)) = prev_monitors.get(prev_focused_idx)
        && let Some(new_idx) = new_monitors.iter().position(|m| {
            m.id == *old_id && same_device((&m.device_id, &m.name), (old_device_id, old_name))
        })
    {
        return Some(new_idx);
    }

    Some(0)
}

fn clamp_focused_monitor_after_removal(wm: &mut WindowManager) -> color_eyre::Result<()> {
    let post_removal_monitor_count = wm.monitors().len();
    let focused_monitor_idx = wm.focused_monitor_idx();
    if post_removal_monitor_count > 0 && focused_monitor_idx >= post_removal_monitor_count {
        wm.focus_monitor(0)?;
    }

    Ok(())
}

fn remove_empty_containers(
    workspace: &mut Workspace,
    empty_containers: Vec<usize>,
    focused_container_idx: usize,
) {
    let mut removed_before_focus = 0usize;
    let mut removed_focused = false;

    for empty_idx in empty_containers.into_iter().rev() {
        if empty_idx == focused_container_idx {
            removed_focused = true;
            workspace.remove_container(empty_idx);
        } else {
            if empty_idx < focused_container_idx {
                removed_before_focus += 1;
            }
            workspace.remove_container_by_idx(empty_idx);
        }
    }

    let remaining = workspace.containers().len();
    if remaining == 0 {
        workspace.focus_container(0);
    } else if !removed_focused {
        let adjusted = focused_container_idx
            .saturating_sub(removed_before_focus)
            .min(remaining - 1);
        workspace.focus_container(adjusted);
    } else if workspace.focused_container_idx() >= remaining {
        workspace.focus_container(remaining - 1);
    }
}

fn cache_disconnected_monitor(
    monitor_cache: &mut HashMap<String, Monitor>,
    preferred_id: String,
    monitor: &Monitor,
) {
    let mut cached_monitor = monitor.clone();
    if let Some(previous) = monitor_cache.get(&preferred_id) {
        for (ws_idx, ws) in cached_monitor.workspaces_mut().iter_mut().enumerate() {
            if ws.workspace_config.is_none()
                && let Some(prev_cfg) = previous
                    .workspaces()
                    .get(ws_idx)
                    .and_then(|p| p.workspace_config.clone())
            {
                ws.workspace_config = Some(prev_cfg);
            }
        }
    }
    monitor_cache.insert(preferred_id, cached_monitor);
}

fn restore_workspace_rules_for_slot(
    workspace_matching_rules: &mut Vec<WorkspaceMatchingRule>,
    monitor_index: usize,
    workspace_index: usize,
    workspace: &Workspace,
) {
    if let Some(rules) = workspace
        .workspace_config
        .as_ref()
        .and_then(|c| c.workspace_rules.as_ref())
    {
        for r in rules {
            let rule = WorkspaceMatchingRule {
                monitor_index,
                workspace_index,
                matching_rule: r.clone(),
                initial_only: false,
            };
            if !workspace_matching_rules.contains(&rule) {
                workspace_matching_rules.push(rule);
            }
        }
    }

    if let Some(rules) = workspace
        .workspace_config
        .as_ref()
        .and_then(|c| c.initial_workspace_rules.as_ref())
    {
        for r in rules {
            let rule = WorkspaceMatchingRule {
                monitor_index,
                workspace_index,
                matching_rule: r.clone(),
                initial_only: true,
            };
            if !workspace_matching_rules.contains(&rule) {
                workspace_matching_rules.push(rule);
            }
        }
    }
}

fn finalize_monitor_removal_state(wm: &mut WindowManager, newly_removed_displays: &[usize]) {
    if !newly_removed_displays.is_empty() {
        let mut m_idx = 0;
        wm.monitors_mut().retain(|_| {
            let keep = !newly_removed_displays.contains(&m_idx);
            m_idx += 1;
            keep
        });
    }

    wm.update_known_hwnds();
}

fn preferred_cache_id(
    dip: &HashMap<usize, String>,
    monitor: &Monitor,
    fallback_id: &str,
) -> String {
    if dip.values().any(|id| id.eq(&monitor.device_id)) {
        monitor.device_id.clone()
    } else if let Some(serial_number_id) = &monitor.serial_number_id
        && !serial_number_id.is_empty()
        && dip.values().any(|id| id.eq(serial_number_id))
    {
        serial_number_id.clone()
    } else {
        fallback_id.to_string()
    }
}

fn reconcile_workspace_matching_rules(
    workspace_rules: &mut Vec<WorkspaceMatchingRule>,
    removed_monitor_indices: &[usize],
) {
    if removed_monitor_indices.is_empty() {
        return;
    }

    workspace_rules.retain_mut(|rule| {
        if removed_monitor_indices.contains(&rule.monitor_index) {
            return false;
        }
        let shift = removed_monitor_indices
            .iter()
            .filter(|&&removed_idx| removed_idx < rule.monitor_index)
            .count();
        rule.monitor_index -= shift;
        true
    });
}

fn snapshot_monitor_identities<'a>(
    monitors: impl IntoIterator<Item = &'a Monitor>,
) -> Vec<(isize, String, String)> {
    monitors
        .into_iter()
        .map(|m| (m.id, m.device_id.clone(), m.name.clone()))
        .collect()
}

fn reindex_workspace_matching_rules_after_addition<'a>(
    workspace_rules: &mut [WorkspaceMatchingRule],
    post_removal_monitors: &[(isize, String, String)],
    monitors: impl IntoIterator<Item = &'a Monitor> + Copy,
) {
    if post_removal_monitors.is_empty() || workspace_rules.is_empty() {
        return;
    }

    let index_map: Vec<Option<usize>> = post_removal_monitors
        .iter()
        .map(|(old_id, old_device_id, old_name)| {
            monitors.into_iter().position(|m| {
                m.id == *old_id && same_device((&m.device_id, &m.name), (old_device_id, old_name))
            })
        })
        .collect();

    if index_map
        .iter()
        .enumerate()
        .all(|(old_idx, new_idx)| *new_idx == Some(old_idx))
    {
        return;
    }

    for rule in workspace_rules.iter_mut() {
        if let Some(Some(new_idx)) = index_map.get(rule.monitor_index) {
            rule.monitor_index = *new_idx;
        }
    }
}

fn needs_reconciliation<'a>(
    monitors: impl IntoIterator<Item = &'a Monitor, IntoIter: ExactSizeIterator> + Copy,
    attached_devices: &[Monitor],
) -> bool {
    monitors.into_iter().len() != attached_devices.len()
        || !disconnected_monitor_indices(monitors, attached_devices).is_empty()
}

/// The device id of a display the OS reports no device path for
const UNKNOWN_DEVICE_ID: &str = "UNKNOWN";

/// Whether `attached`, a display the OS reports, is the same display as `monitor` in our state
///
/// A missing or empty serial number says nothing about a display, since many have none (virtual
/// displays among them), so two of them are not the same display for lacking one. The same goes for
/// the device id of a display without a device path, which is shared by every such display; only
/// the name of those tells them apart.
fn same_display(attached: &Monitor, monitor: &Monitor) -> bool {
    if let (Some(attached_snid), Some(monitor_snid)) =
        (&attached.serial_number_id, &monitor.serial_number_id)
        && !attached_snid.is_empty()
        && attached_snid.eq(monitor_snid)
    {
        return true;
    }

    same_device(
        (&attached.device_id, &attached.name),
        (&monitor.device_id, &monitor.name),
    )
}

/// Whether two displays, each given as its device id and name, are the same device
pub fn same_device((device_id, name): (&str, &str), (other_id, other_name): (&str, &str)) -> bool {
    device_id.eq(other_id) && (device_id != UNKNOWN_DEVICE_ID || name.eq(other_name))
}

/// The indices of the monitors in our state which none of the attached displays is
fn disconnected_monitor_indices<'a>(
    monitors: impl IntoIterator<Item = &'a Monitor>,
    attached: &[Monitor],
) -> Vec<usize> {
    monitors
        .into_iter()
        .enumerate()
        .filter(|(_, m)| !attached.iter().any(|a| same_display(a, m)))
        .map(|(idx, _)| idx)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_manager_event::WindowManagerEvent;
    use crossbeam_channel::Sender;
    use crossbeam_channel::bounded;
    use std::path::PathBuf;
    use uuid::Uuid;
    use windows::Win32::Devices::Display::DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY;
    // NOTE: Using RECT instead of RECT since I get a mismatched type error. Can be updated if
    // needed.
    use windows::Win32::Foundation::RECT;

    // Creating a Mock Display Provider
    #[derive(Clone)]
    struct MockDevice {
        hmonitor: isize,
        device_path: String,
        device_name: String,
        device_description: String,
        serial_number_id: Option<String>,
        size: RECT,
        work_area_size: RECT,
        device_key: String,
        output_technology: Option<DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY>,
    }

    impl From<MockDevice> for win32_display_data::Device {
        fn from(mock: MockDevice) -> Self {
            win32_display_data::Device {
                hmonitor: mock.hmonitor,
                device_path: mock.device_path,
                device_name: mock.device_name,
                device_description: mock.device_description,
                serial_number_id: mock.serial_number_id,
                size: mock.size,
                work_area_size: mock.work_area_size,
                device_key: mock.device_key,
                output_technology: mock.output_technology,
            }
        }
    }

    // Creating a Window Manager Instance
    struct TestContext {
        socket_path: Option<PathBuf>,
    }

    impl Drop for TestContext {
        fn drop(&mut self) {
            if let Some(socket_path) = &self.socket_path {
                // Clean up the socket file
                if let Err(e) = std::fs::remove_file(socket_path) {
                    tracing::warn!("Failed to remove socket file: {}", e);
                }
            }
        }
    }

    fn setup_window_manager() -> (WindowManager, TestContext) {
        let (_sender, receiver): (Sender<WindowManagerEvent>, Receiver<WindowManagerEvent>) =
            bounded(1);

        // Temporary socket path for testing
        let socket_name = format!("komorebi-test-{}.sock", Uuid::new_v4());
        let socket_path = PathBuf::from(socket_name);

        // Create a new WindowManager instance
        let wm = match WindowManager::new(receiver, Some(socket_path.clone())) {
            Ok(manager) => manager,
            Err(e) => {
                panic!("Failed to create WindowManager: {e}");
            }
        };

        (
            wm,
            TestContext {
                socket_path: Some(socket_path),
            },
        )
    }

    #[test]
    fn test_send_notification() {
        // Create a monitor notification
        let notification = MonitorNotification::ResolutionScalingChanged;

        // Use the send_notification function to send the notification
        send_notification(notification);

        // Receive the notification from the channel
        let received = event_rx().try_recv();

        // Check if we received the notification and if it matches what we sent
        match received {
            Ok(notification) => {
                assert_eq!(notification, MonitorNotification::ResolutionScalingChanged);
            }
            Err(e) => panic!("Failed to receive MonitorNotification: {e}"),
        }
    }

    #[test]
    fn test_channel_bounded_capacity() {
        let (_, receiver) = channel();

        // Fill the channel to its capacity (20 messages)
        for _ in 0..20 {
            send_notification(MonitorNotification::WorkAreaChanged);
        }

        // Attempt to send another message (should be dropped)
        send_notification(MonitorNotification::ResolutionScalingChanged);

        // Verify the channel contains only the first 20 messages
        for _ in 0..20 {
            let notification = match receiver.try_recv() {
                Ok(notification) => notification,
                Err(e) => panic!("Failed to receive MonitorNotification: {e}"),
            };
            assert_eq!(
                notification,
                MonitorNotification::WorkAreaChanged,
                "Unexpected notification in the channel"
            );
        }

        // Verify that no additional messages are in the channel
        assert!(
            receiver.try_recv().is_err(),
            "Channel should be empty after consuming all messages"
        );
    }

    #[test]
    fn test_insert_in_monitor_cache() {
        let m = monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "Test Monitor".to_string(),
            "Test Device".to_string(),
            "Test Device ID".to_string(),
            Some("TestMonitorID".to_string()),
        );

        // Insert the monitor into the cache
        insert_in_monitor_cache("TestMonitorID", m.clone());

        // Retrieve the monitor from the cache
        let cache = MONITOR_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock();
        let retrieved_monitor = cache.get("TestMonitorID");

        // Check that the monitor was inserted correctly and matches the expected value
        assert_eq!(retrieved_monitor, Some(&m));
    }

    #[test]
    fn test_insert_two_monitors_cache() {
        let m1 = monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "Test Monitor".to_string(),
            "Test Device".to_string(),
            "Test Device ID".to_string(),
            Some("TestMonitorID".to_string()),
        );

        let m2 = monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "Test Monitor 2".to_string(),
            "Test Device 2".to_string(),
            "Test Device ID 2".to_string(),
            Some("TestMonitorID2".to_string()),
        );

        // Insert the first monitor into the cache
        insert_in_monitor_cache("TestMonitorID", m1.clone());

        // Insert the second monitor into the cache
        insert_in_monitor_cache("TestMonitorID2", m2.clone());

        // Retrieve the cache to check if the first and second monitors are present
        let cache = MONITOR_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock();

        // Check if Monitor 1 was found in the cache
        assert_eq!(
            cache.get("TestMonitorID"),
            Some(&m1),
            "Monitor cache should contain monitor 1"
        );

        // Check if Monitor 2 was found in the cache
        assert_eq!(
            cache.get("TestMonitorID2"),
            Some(&m2),
            "Monitor cache should contain monitor 2"
        );
    }

    #[test]
    fn test_listen_for_notifications() {
        // Create a WindowManager instance for testing
        let (wm, _test_context) = setup_window_manager();

        // Start the notification listener
        let result = listen_for_notifications(Arc::new(Mutex::new(wm)));

        // Check if the listener started successfully
        assert!(result.is_ok(), "Failed to start notification listener");

        // Test sending a notification
        send_notification(MonitorNotification::DisplayConnectionChange);

        // Receive the notification from the channel
        let received = event_rx().try_recv();

        // Check if we received the notification and if it matches what we sent
        match received {
            Ok(notification) => {
                assert_eq!(notification, MonitorNotification::DisplayConnectionChange);
            }
            Err(e) => panic!("Failed to receive MonitorNotification: {e}"),
        }
    }

    #[test]
    fn test_attached_display_devices() {
        // Define mock display data
        let mock_monitor = MockDevice {
            hmonitor: 1,
            device_path: String::from(
                "\\\\?\\DISPLAY#ABC123#4&123456&0&UID0#{saucepackets-4321-5678-2468-abc123456789}",
            ),
            device_name: String::from("\\\\.\\DISPLAY1"),
            device_description: String::from("Display description"),
            serial_number_id: Some(String::from("SaucePackets123")),
            device_key: String::from("Mock Key"),
            size: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            work_area_size: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            output_technology: Some(DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY(0)),
        };

        // Create a closure to simulate the display provider
        let display_provider = || {
            vec![Ok::<win32_display_data::Device, win32_display_data::Error>(
                win32_display_data::Device::from(mock_monitor.clone()),
            )]
            .into_iter()
        };

        // Should contain the mock monitor
        let result = attached_display_devices(display_provider).ok();
        if let Some(monitors) = result {
            // Check Number of monitors
            assert_eq!(monitors.len(), 1, "Expected one monitor");

            // hmonitor
            assert_eq!(monitors[0].id, 1);

            // device name
            assert_eq!(monitors[0].name, String::from("DISPLAY1"));

            // Device
            assert_eq!(monitors[0].device, String::from("ABC123"));

            // Device ID
            assert_eq!(
                monitors[0].device_id,
                String::from("ABC123-4&123456&0&UID0")
            );

            // Check monitor serial number id
            assert_eq!(
                monitors[0].serial_number_id,
                Some(String::from("SaucePackets123")),
            );
        } else {
            panic!("No monitors found");
        }
    }

    fn display(id: isize, name: &str, device_id: &str, serial: Option<&str>) -> Monitor {
        monitor::new(
            id,
            Rect::default(),
            Rect::default(),
            name.to_string(),
            device_id.split('-').next().unwrap_or_default().to_string(),
            device_id.to_string(),
            serial.map(String::from),
        )
    }

    const PRIMARY: &str = "Default_Monitor-4&183790ca&0&UID0";

    // the displays of the virtual machine in which the unplug was recorded: neither has a serial
    // number, and the second one has no device path either
    fn vm_primary() -> Monitor {
        display(65537, "DISPLAY1", PRIMARY, None)
    }

    fn vm_secondary() -> Monitor {
        display(131073, "DISPLAY2", "UNKNOWN", None)
    }

    #[test]
    fn a_display_without_a_serial_number_is_not_the_one_that_is_left() {
        // the OS reports the primary only, and under a new handle as it does after a hotplug
        let attached = [display(393783, "DISPLAY1", PRIMARY, None)];
        let state = [vm_primary(), vm_secondary()];

        assert_eq!(disconnected_monitor_indices(&state, &attached), vec![1]);
    }

    #[test]
    fn a_display_without_a_device_path_is_kept_while_it_is_attached() {
        // the primary is the one unplugged
        let attached = [display(131073, "DISPLAY2", "UNKNOWN", None)];
        let state = [vm_primary(), vm_secondary()];

        assert_eq!(disconnected_monitor_indices(&state, &attached), vec![0]);
    }

    #[test]
    fn nothing_is_disconnected_while_every_display_is_attached() {
        let attached = [vm_primary(), vm_secondary()];
        let state = [vm_primary(), vm_secondary()];

        assert!(disconnected_monitor_indices(&state, &attached).is_empty());
    }

    #[test]
    fn displays_without_a_device_path_are_told_apart_by_name() {
        let third = display(131074, "DISPLAY3", "UNKNOWN", None);
        let state = [vm_primary(), vm_secondary(), third];

        // the second is attached, the third is not
        let attached = [vm_primary(), vm_secondary()];
        assert_eq!(disconnected_monitor_indices(&state, &attached), vec![2]);

        // the third is attached, the second is not
        let attached = [vm_primary(), display(131074, "DISPLAY3", "UNKNOWN", None)];
        assert_eq!(disconnected_monitor_indices(&state, &attached), vec![1]);
    }

    #[test]
    fn empty_serial_numbers_do_not_identify_a_display() {
        let state = [
            display(1, "DISPLAY1", "AAA-1", Some("")),
            display(2, "DISPLAY2", "BBB-2", Some("")),
        ];
        let attached = [display(1, "DISPLAY1", "AAA-1", Some(""))];

        assert_eq!(disconnected_monitor_indices(&state, &attached), vec![1]);
    }

    #[test]
    fn a_serial_number_still_identifies_a_display_that_moved_to_another_port() {
        let state = [
            display(1, "DISPLAY1", "AAA-1", Some("S1")),
            display(2, "DISPLAY2", "BBB-2", Some("S2")),
        ];
        let attached = [
            display(1, "DISPLAY1", "AAA-1", Some("S1")),
            display(3, "DISPLAY3", "CCC-3", Some("S2")),
        ];

        assert!(disconnected_monitor_indices(&state, &attached).is_empty());
    }

    #[test]
    fn a_new_serial_number_does_not_make_a_display_a_new_one() {
        let state = [display(2, "DISPLAY2", "BBB-2", Some("S2"))];
        let attached = [display(2, "DISPLAY2", "BBB-2", Some("S9"))];

        // the device id is the same, so it is the same display with a new serial number
        assert!(disconnected_monitor_indices(&state, &attached).is_empty());
    }

    #[test]
    fn displays_without_a_device_path_are_the_same_device_by_name_only() {
        assert!(same_device(
            ("UNKNOWN", "DISPLAY2"),
            ("UNKNOWN", "DISPLAY2")
        ));
        assert!(!same_device(
            ("UNKNOWN", "DISPLAY2"),
            ("UNKNOWN", "DISPLAY3")
        ));
        assert!(same_device(("AAA-1", "DISPLAY1"), ("AAA-1", "DISPLAY7")));
        assert!(!same_device(("AAA-1", "DISPLAY1"), ("BBB-2", "DISPLAY1")));
    }

    #[test]
    fn ext01_active_pause_skips_display_change_while_suspended_or_locked() {
        let active = AtomicBool::new(false);

        assert_eq!(
            evaluate_active_gate(&active, MonitorNotification::DisplayConnectionChange),
            NotificationAction::Skip,
            "DisplayConnectionChange must be skipped while reconciliator is paused"
        );
        assert_eq!(
            evaluate_active_gate(&active, MonitorNotification::WorkAreaChanged),
            NotificationAction::Skip,
            "WorkAreaChanged must be skipped while reconciliator is paused"
        );
        assert_eq!(
            evaluate_active_gate(&active, MonitorNotification::ResolutionScalingChanged),
            NotificationAction::Skip,
            "ResolutionScalingChanged must be skipped while reconciliator is paused"
        );
        assert!(
            !active.load_consume(),
            "ACTIVE must remain false until resume or unlock"
        );

        assert_eq!(
            evaluate_active_gate(&active, MonitorNotification::SessionUnlocked),
            NotificationAction::Process { reactivated: true },
            "SessionUnlocked must reactivate reconciliator"
        );
        assert!(active.load_consume(), "ACTIVE must be true after unlock");
        assert_eq!(
            evaluate_active_gate(&active, MonitorNotification::DisplayConnectionChange),
            NotificationAction::Process { reactivated: false },
            "DisplayConnectionChange must be processed once active"
        );
    }

    #[test]
    fn ext01_zero_monitor_after_verification_skips_reconciliation() {
        assert_eq!(
            classify_removal_verification(2, 0),
            RemovalVerificationOutcome::SkipEmpty,
            "0 attached devices after 3s verification sleep must skip reconciliation"
        );
        assert_eq!(
            classify_removal_verification(2, 2),
            RemovalVerificationOutcome::Transient
        );
        assert_eq!(
            classify_removal_verification(2, 1),
            RemovalVerificationOutcome::ConfirmRemoval
        );
    }

    #[test]
    fn ext01_zero_monitor_focus_clamp_does_not_crash() {
        let (mut wm, _ctx) = setup_window_manager();
        assert_eq!(wm.monitors().len(), 0);

        let result = clamp_focused_monitor_after_removal(&mut wm);
        assert!(
            result.is_ok(),
            "clamping focus on 0 monitors must not call focus_monitor(0) and fail: {:?}",
            result
        );
    }

    #[test]
    fn ext01_cache_restore_empty_containers_preserves_live_container() {
        use crate::container::Container;
        use crate::window::Window;

        let mut workspace = Workspace::default();
        workspace.containers_mut().push_back(Container::default());
        workspace.containers_mut().push_back(Container::default());

        let mut live_container = Container::default();
        live_container.windows_mut().push_back(Window::from(42));
        workspace.containers_mut().push_back(live_container);

        remove_empty_containers(&mut workspace, vec![0, 1], 0);

        assert_eq!(
            workspace.containers().len(),
            1,
            "exactly the 1 live container should remain"
        );
        let remaining_hwnds: Vec<isize> = workspace
            .containers()
            .iter()
            .flat_map(|c| c.windows().iter().map(|w| w.hwnd))
            .collect();
        assert_eq!(
            remaining_hwnds,
            vec![42],
            "live container window 42 must not be deleted by ascending index shift"
        );
    }

    #[test]
    fn ext01_known_hwnds_reindexed_after_monitor_removal() {
        use crate::container::Container;
        use crate::window::Window;

        let (mut wm, _ctx) = setup_window_manager();

        let mut m1 = display(1, "DISPLAY1", "AAA-1", Some("S1"));
        let mut c1 = Container::default();
        c1.windows_mut().push_back(Window::from(100));
        if let Some(ws1) = m1.workspaces_mut().front_mut() {
            ws1.containers_mut().push_back(c1);
        }

        let mut m2 = display(2, "DISPLAY2", "BBB-2", Some("S2"));
        let mut c2 = Container::default();
        c2.windows_mut().push_back(Window::from(200));
        if let Some(ws2) = m2.workspaces_mut().front_mut() {
            ws2.containers_mut().push_back(c2);
        }

        wm.monitors_mut().push_back(m1);
        wm.monitors_mut().push_back(m2);
        wm.update_known_hwnds();

        assert_eq!(wm.known_hwnds.get(&100), Some(&(0, 0)));
        assert_eq!(wm.known_hwnds.get(&200), Some(&(1, 0)));

        // Remove monitor 0 (DISPLAY1); monitor 1 (DISPLAY2) shifts to index 0
        finalize_monitor_removal_state(&mut wm, &[0]);

        assert_eq!(wm.monitors().len(), 1);
        assert!(
            !wm.known_hwnds.contains_key(&100),
            "removed monitor window 100 must not remain in known_hwnds"
        );
        assert_eq!(
            wm.known_hwnds.get(&200),
            Some(&(0, 0)),
            "surviving monitor window 200 must be reindexed from monitor 1 to monitor 0"
        );
    }

    #[test]
    fn ext01_preferred_cache_id_matches_serial_number_preference() {
        let mut dip = HashMap::new();
        dip.insert(0, "SERIAL-42".to_string());
        dip.insert(1, "OTHER-DEVICE".to_string());

        let m = display(1, "DISPLAY1", "DEV-1", Some("SERIAL-42"));
        assert_eq!(
            preferred_cache_id(&dip, &m, "FALLBACK"),
            "SERIAL-42",
            "serial_number_id preference must be found even when device_id check misses"
        );
    }

    #[test]
    fn ext01_workspace_matching_rules_reindexed_on_monitor_removal() {
        use crate::ApplicationIdentifier;
        use crate::config_generation::IdWithIdentifier;
        use crate::config_generation::MatchingRule;

        let make_rule = |monitor_index: usize, app: &str| WorkspaceMatchingRule {
            monitor_index,
            workspace_index: 0,
            matching_rule: MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: app.to_string(),
                matching_strategy: None,
            }),
            initial_only: false,
        };

        let mut rules = vec![
            make_rule(0, "m0.exe"),
            make_rule(1, "m1.exe"),
            make_rule(2, "m2.exe"),
        ];

        reconcile_workspace_matching_rules(&mut rules, &[0]);

        let remaining: Vec<(usize, String)> = rules
            .into_iter()
            .map(|r| {
                let id = match r.matching_rule {
                    MatchingRule::Simple(id) => id.id,
                    MatchingRule::Composite(_) => String::new(),
                };
                (r.monitor_index, id)
            })
            .collect();

        assert_eq!(
            remaining,
            vec![(0, "m1.exe".to_string()), (1, "m2.exe".to_string())],
            "remaining rules must shift monitor_index down after monitor 0 is removed"
        );
    }

    #[test]
    fn ext01_same_count_monitor_swap_requires_reconciliation() {
        let state = [
            display(1, "DISPLAY1", "AAA-1", Some("S1")),
            display(2, "DISPLAY2", "BBB-2", Some("S2")),
        ];
        let same_attached = [
            display(1, "DISPLAY1", "AAA-1", Some("S1")),
            display(2, "DISPLAY2", "BBB-2", Some("S2")),
        ];
        let swapped_attached = [
            display(1, "DISPLAY1", "AAA-1", Some("S1")),
            display(3, "DISPLAY3", "CCC-3", Some("S3")),
        ];

        assert!(
            !needs_reconciliation(&state, &same_attached),
            "identical monitors should not require reconciliation"
        );
        assert!(
            needs_reconciliation(&state, &swapped_attached),
            "same monitor count with a swapped display must trigger reconciliation"
        );
    }

    #[test]
    fn ext01_workspace_matching_rules_reindexed_after_preferred_monitor_insertion() {
        use crate::ApplicationIdentifier;
        use crate::config_generation::IdWithIdentifier;
        use crate::config_generation::MatchingRule;

        let make_rule =
            |monitor_index: usize, app: &str, initial_only: bool| WorkspaceMatchingRule {
                monitor_index,
                workspace_index: 0,
                matching_rule: MatchingRule::Simple(IdWithIdentifier {
                    kind: ApplicationIdentifier::Exe,
                    id: app.to_string(),
                    matching_strategy: None,
                }),
                initial_only,
            };

        let m0 = display(10, "DISPLAY1", "DEV-0", Some("SERIAL-0"));
        let m1 = display(20, "DISPLAY2", "DEV-1", Some("SERIAL-1"));

        let mut rules = vec![
            make_rule(0, "m0.exe", false),
            make_rule(1, "chrome.exe", false),
            make_rule(1, "zed.exe", true),
        ];

        // Monitor 0 disconnects: its rule is dropped and Monitor 1's rules shift 1 -> 0
        reconcile_workspace_matching_rules(&mut rules, &[0]);
        let post_removal = [m1.clone()];
        let snapshot = snapshot_monitor_identities(&post_removal);

        // Monitor 0 reconnects and DISPLAY_INDEX_PREFERENCES inserts it at index 0,
        // shifting surviving Monitor 1 from index 0 -> index 1
        let post_addition = [m0, m1];
        reindex_workspace_matching_rules_after_addition(&mut rules, &snapshot, &post_addition);

        // Cache-restore loop then pushes Monitor 0's cached rule at index 0
        rules.push(make_rule(0, "m0.exe", false));

        let got: Vec<(usize, bool, String)> = rules
            .into_iter()
            .map(|r| {
                let id = match r.matching_rule {
                    MatchingRule::Simple(s) => s.id,
                    MatchingRule::Composite(_) => String::new(),
                };
                (r.monitor_index, r.initial_only, id)
            })
            .collect();

        assert_eq!(
            got,
            vec![
                (1, false, "chrome.exe".to_string()),
                (1, true, "zed.exe".to_string()),
                (0, false, "m0.exe".to_string()),
            ],
            "surviving monitor rules must shift back from 0 -> 1 before reconnected monitor 0 pushes its rules"
        );
    }

    #[test]
    fn ext01_workspace_matching_rules_reindexed_multi_monitor_non_cascading() {
        use crate::ApplicationIdentifier;
        use crate::config_generation::IdWithIdentifier;
        use crate::config_generation::MatchingRule;

        let make_rule = |monitor_index: usize, app: &str| WorkspaceMatchingRule {
            monitor_index,
            workspace_index: 0,
            matching_rule: MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: app.to_string(),
                matching_strategy: None,
            }),
            initial_only: false,
        };

        let m0 = display(10, "DISPLAY1", "DEV-0", Some("S0"));
        let m1 = display(20, "DISPLAY2", "DEV-1", Some("S1"));
        let m2 = display(30, "DISPLAY3", "DEV-2", Some("S2"));

        let post_removal = [m1.clone(), m2.clone()];
        let snapshot = snapshot_monitor_identities(&post_removal);
        let mut rules = vec![make_rule(0, "m1.exe"), make_rule(1, "m2.exe")];

        let post_addition = [m0, m1, m2];
        reindex_workspace_matching_rules_after_addition(&mut rules, &snapshot, &post_addition);

        assert_eq!(rules[0].monitor_index, 1);
        assert_eq!(rules[1].monitor_index, 2);
    }

    #[test]
    fn ext01_workspace_matching_rules_unchanged_when_new_monitor_appended() {
        use crate::ApplicationIdentifier;
        use crate::config_generation::IdWithIdentifier;
        use crate::config_generation::MatchingRule;

        let m0 = display(10, "DISPLAY1", "DEV-0", Some("S0"));
        let m1 = display(20, "DISPLAY2", "DEV-1", Some("S1"));

        let post_removal = [m0.clone()];
        let snapshot = snapshot_monitor_identities(&post_removal);
        let mut rules = vec![WorkspaceMatchingRule {
            monitor_index: 0,
            workspace_index: 0,
            matching_rule: MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: "m0.exe".to_string(),
                matching_strategy: None,
            }),
            initial_only: false,
        }];

        let post_addition = [m0, m1];
        reindex_workspace_matching_rules_after_addition(&mut rules, &snapshot, &post_addition);

        assert_eq!(rules[0].monitor_index, 0);
    }

    #[test]
    fn lamport_replay_pause_gate_separates_lock_and_suspend() {
        let locked = AtomicBool::new(false);
        let suspended = AtomicBool::new(false);
        let active = AtomicBool::new(true);

        assert_eq!(
            evaluate_pause_gate(
                &locked,
                &suspended,
                &active,
                MonitorNotification::SessionLocked
            ),
            NotificationAction::Skip
        );
        assert_eq!(
            evaluate_pause_gate(
                &locked,
                &suspended,
                &active,
                MonitorNotification::EnteringSuspendedState
            ),
            NotificationAction::Skip
        );
        // Resuming from suspend while STILL locked must NOT reactivate reconciliation!
        assert_eq!(
            evaluate_pause_gate(
                &locked,
                &suspended,
                &active,
                MonitorNotification::ResumingFromSuspendedState
            ),
            NotificationAction::Skip
        );
        assert!(!active.load(Ordering::SeqCst));
        // Only unlocking after resume reactivates
        assert_eq!(
            evaluate_pause_gate(
                &locked,
                &suspended,
                &active,
                MonitorNotification::SessionUnlocked
            ),
            NotificationAction::Process { reactivated: true }
        );
        assert!(active.load(Ordering::SeqCst));
    }

    #[test]
    fn lamport_replay_removal_verification_checks_identity_not_count() {
        let m0 = display(10, "DISPLAY1", "DEV-0", Some("S0"));
        let m1 = display(20, "DISPLAY2", "DEV-1", Some("S1"));
        let m2 = display(30, "DISPLAY3", "DEV-2", Some("S2"));

        let pre_sleep = snapshot_monitor_identities(&[m0.clone(), m1]);
        // Unplug m1 and plug m2: count is still 2, but m1 is gone -> MUST ConfirmRemoval!
        assert_eq!(
            classify_removal_verification_by_identity(&pre_sleep, &[m0.clone(), m2]),
            RemovalVerificationOutcome::ConfirmRemoval
        );
        // Empty re-query -> SkipEmpty
        assert_eq!(
            classify_removal_verification_by_identity(&pre_sleep, &[]),
            RemovalVerificationOutcome::SkipEmpty
        );
    }

    #[test]
    fn lamport_replay_focus_remaps_across_removal_and_preferred_insert() {
        let m0 = display(10, "DISPLAY1", "DEV-0", Some("S0"));
        let m1 = display(20, "DISPLAY2", "DEV-1", Some("S1"));
        let m2 = display(30, "DISPLAY3", "DEV-2", Some("S2"));

        // Removal: [m0, m1, m2] with focus on m2 (idx 2); remove m0 -> [m1, m2], focus stays on m2 (idx 1)
        let before_rm = snapshot_monitor_identities(&[m0.clone(), m1.clone(), m2.clone()]);
        let after_rm = std::collections::VecDeque::from([m1.clone(), m2.clone()]);
        assert_eq!(
            remap_focused_monitor_index(&before_rm, 2, &after_rm),
            Some(1)
        );

        // Preferred-index insert: [m1] focused (idx 0); insert m0 at slot 0 -> [m0, m1], focus moves to idx 1 (m1)
        let before_add = snapshot_monitor_identities(std::slice::from_ref(&m1));
        let after_add = std::collections::VecDeque::from([m0, m1]);
        assert_eq!(
            remap_focused_monitor_index(&before_add, 0, &after_add),
            Some(1)
        );
    }

    #[test]
    fn lamport_replay_remove_empty_containers_keeps_focus_in_bounds() {
        let mut ws = Workspace::default();
        let empty0 = crate::container::Container::default();
        let empty1 = crate::container::Container::default();
        let mut live2 = crate::container::Container::default();
        live2
            .windows_mut()
            .push_back(crate::window::Window::from(5001));
        ws.containers_mut().push_back(empty0);
        ws.containers_mut().push_back(empty1);
        ws.containers_mut().push_back(live2);
        ws.focus_container(2);

        remove_empty_containers(&mut ws, vec![0, 1], 2);
        assert_eq!(ws.containers().len(), 1);
        assert_eq!(ws.focused_container_idx(), 0);
        assert!(ws.focused_container().is_some());
    }

    #[test]
    fn lamport_replay_e2e_1238_restart_hotplug_chrome_trace()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::WorkspaceConfig;
        use crate::config_generation::MatchingRule;
        use crate::container::Container;
        use crate::ring::Ring;
        use crate::window::Window;
        use std::sync::atomic::AtomicU64;
        use uds_windows::UnixListener;

        static TRACE_SOCK_SEQ: AtomicU64 = AtomicU64::new(0);

        let d1_cfg: WorkspaceConfig = serde_json::from_value(serde_json::json!({
            "name": "term",
            "layout": "BSP",
            "workspace_rules": [
                { "kind": "Exe", "id": "WindowsTerminal.exe", "matching_strategy": "Equals" }
            ]
        }))?;
        let d2_cfg: WorkspaceConfig = serde_json::from_value(serde_json::json!({
            "name": "browser",
            "layout": "BSP",
            "workspace_rules": [
                { "kind": "Exe", "id": "chrome.exe", "matching_strategy": "Equals" }
            ]
        }))?;

        let make_mon = |id: isize, name: &str, dev: &str, serial: &str, cfg: &WorkspaceConfig| {
            let mut m = Monitor::placeholder();
            m.id = id;
            m.name = name.to_string();
            m.device_id = dev.to_string();
            m.serial_number_id = Some(serial.to_string());
            let ws = Workspace {
                name: Some(cfg.name.clone()),
                workspace_config: Some(cfg.clone()),
                ..Default::default()
            };
            m.workspaces_mut().push_back(ws);
            m
        };

        let m1 = make_mon(101, "DISPLAY2", "DEV-D1", "SERIAL-DISPLAY-1", &d1_cfg);
        let mut m2 = make_mon(202, "DISPLAY1", "DEV-D2", "SERIAL-DISPLAY-2", &d2_cfg);
        let mut chrome_c = Container::default();
        chrome_c.windows_mut().push_back(Window::from(4785338));
        m2.workspaces_mut()[0].containers_mut().push_back(chrome_c);

        let mut monitors = Ring::default();
        monitors.elements_mut().push_back(m1.clone());
        monitors.elements_mut().push_back(m2.clone());

        let sock_path = std::env::temp_dir().join(format!(
            "komorebi_trace_e2e_{}_{}.sock",
            std::process::id(),
            TRACE_SOCK_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&sock_path);
        let (_tx, rx) = crossbeam_channel::unbounded();
        let mut wm = WindowManager {
            monitors,
            monitor_usr_idx_map: HashMap::from([(0, 0), (1, 1)]),
            incoming_events: rx,
            command_listener: UnixListener::bind(&sock_path)?,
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
            hotwatch: hotwatch::Hotwatch::new()?,
            pending_move_op: Arc::new(None),
            has_pending_raise_op: false,
            already_moved_window_handles: Default::default(),
            known_hwnds: HashMap::new(),
            uncloack_to_ignore: 0,
        };

        let mut monitor_cache: HashMap<String, Monitor> = HashMap::new();
        monitor_cache.insert("SERIAL-DISPLAY-1".to_string(), m1);
        monitor_cache.insert("SERIAL-DISPLAY-2".to_string(), m2);

        let mut rules: Vec<WorkspaceMatchingRule> = Vec::new();
        restore_workspace_rules_for_slot(&mut rules, 0, 0, &wm.monitors()[0].workspaces()[0]);
        restore_workspace_rules_for_slot(&mut rules, 1, 0, &wm.monitors()[1].workspaces()[0]);

        let mut dumped_valid = false;
        let mut chrome_mon: usize = 2; // Logical Display 2 (SERIAL-DISPLAY-2)
        let mut trace_steps: Vec<serde_json::Value> = Vec::new();

        let rule_id_for = |rs: &[WorkspaceMatchingRule], exe: &str| -> usize {
            rs.iter()
                .find(|r| match &r.matching_rule {
                    MatchingRule::Simple(s) => s.id == exe,
                    MatchingRule::Composite(_) => false,
                })
                .map_or(0, |r| r.monitor_index + 1)
        };
        let has_dup_rules = |rs: &[WorkspaceMatchingRule]| -> bool {
            rs.iter().enumerate().any(|(i, r)| rs[i + 1..].contains(r))
        };
        let record_step = |trace: &mut Vec<serde_json::Value>,
                           wm: &WindowManager,
                           cache: &HashMap<String, Monitor>,
                           rules: &[WorkspaceMatchingRule],
                           dumped: bool,
                           chrome_display: usize,
                           event: &str| {
            let wm_seq: Vec<usize> = wm
                .monitors()
                .iter()
                .map(|m| if m.id == 101 { 1 } else { 2 })
                .collect();
            let live_cfg_for = |id: isize, fallback_key: &str| -> bool {
                wm.monitors().iter().find(|m| m.id == id).map_or_else(
                    || {
                        cache
                            .get(fallback_key)
                            .and_then(|c| c.workspaces().front())
                            .is_some_and(|w| w.workspace_config.is_some())
                    },
                    |m| m.workspaces()[0].workspace_config.is_some(),
                )
            };
            let cache_cfg_for = |key: &str| -> bool {
                cache
                    .get(key)
                    .and_then(|c| c.workspaces().front())
                    .is_some_and(|w| w.workspace_config.is_some())
            };
            trace.push(serde_json::json!({
                "wm_monitors": wm_seq,
                "live_has_cfg": {
                    "1": live_cfg_for(101, "SERIAL-DISPLAY-1"),
                    "2": live_cfg_for(202, "SERIAL-DISPLAY-2"),
                },
                "cache_has_cfg": {
                    "1": cache_cfg_for("SERIAL-DISPLAY-1"),
                    "2": cache_cfg_for("SERIAL-DISPLAY-2"),
                },
                "dumped_valid": dumped,
                "rule_idx": {
                    "1": rule_id_for(rules, "WindowsTerminal.exe"),
                    "2": rule_id_for(rules, "chrome.exe"),
                },
                "rule_dup": has_dup_rules(rules),
                "chrome_mon": chrome_display,
                "last_event": event,
            }));
        };

        // Step 1: Postload
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "Postload",
        );

        // Step 2: DumpState (komorebi.state.json strips workspace_config = None)
        let saved_json = serde_json::to_string(&State::from(&wm))?;
        let saved_state: State = serde_json::from_str(&saved_json)?;
        dumped_valid = true;
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "DumpState",
        );

        // Step 3: ApplyState on quick restart (MUST preserve workspace_config on both monitors)
        wm.apply_state(saved_state);
        dumped_valid = false;
        assert!(wm.monitors()[0].workspaces()[0].workspace_config.is_some());
        assert!(wm.monitors()[1].workspaces()[0].workspace_config.is_some());
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "ApplyState",
        );

        // Step 4: Disconnect Display 1 (SERIAL-DISPLAY-1 at slot 0)
        cache_disconnected_monitor(
            &mut monitor_cache,
            "SERIAL-DISPLAY-1".to_string(),
            &wm.monitors()[0],
        );
        reconcile_workspace_matching_rules(&mut rules, &[0]);
        finalize_monitor_removal_state(&mut wm, &[0]);
        assert_eq!(wm.monitors().len(), 1);
        assert_eq!(rule_id_for(&rules, "WindowsTerminal.exe"), 0);
        assert_eq!(rule_id_for(&rules, "chrome.exe"), 1);
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "Disconnect1",
        );

        // Step 5: Reconnect Display 1 at preferred slot 0 -> Chrome rule shifts 0 -> 1 AND D1 rules restore!
        let pre_add = snapshot_monitor_identities(wm.monitors());
        let restored_d1 = monitor_cache
            .get("SERIAL-DISPLAY-1")
            .ok_or("missing cached D1")?
            .clone();
        wm.monitors_mut().push_front(restored_d1);
        reindex_workspace_matching_rules_after_addition(&mut rules, &pre_add, wm.monitors());
        let d1_ws0 = wm.monitors()[0].workspaces()[0].clone();
        restore_workspace_rules_for_slot(&mut rules, 0, 0, &d1_ws0);
        assert_eq!(rule_id_for(&rules, "WindowsTerminal.exe"), 1);
        assert_eq!(rule_id_for(&rules, "chrome.exe"), 2);
        assert!(!has_dup_rules(&rules));
        // Chrome rule target is wm.monitors()[1] (Display 2), NEVER Display 1!
        assert_eq!(wm.monitors()[rule_id_for(&rules, "chrome.exe") - 1].id, 202);
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "Reconnect1",
        );

        // Step 6: Disconnect Display 2 (SERIAL-DISPLAY-2 at slot 1) -> Chrome temporarily lands on Display 1
        cache_disconnected_monitor(
            &mut monitor_cache,
            "SERIAL-DISPLAY-2".to_string(),
            &wm.monitors()[1],
        );
        reconcile_workspace_matching_rules(&mut rules, &[1]);
        finalize_monitor_removal_state(&mut wm, &[1]);
        chrome_mon = 1;
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "Disconnect2",
        );

        // Step 7: Reconnect Display 2 at slot 1 -> rules restored cleanly
        let pre_add2 = snapshot_monitor_identities(wm.monitors());
        let restored_d2 = monitor_cache
            .get("SERIAL-DISPLAY-2")
            .ok_or("missing cached D2")?
            .clone();
        wm.monitors_mut().push_back(restored_d2);
        reindex_workspace_matching_rules_after_addition(&mut rules, &pre_add2, wm.monitors());
        let d2_ws0 = wm.monitors()[1].workspaces()[0].clone();
        restore_workspace_rules_for_slot(&mut rules, 1, 0, &d2_ws0);
        assert_eq!(rule_id_for(&rules, "WindowsTerminal.exe"), 1);
        assert_eq!(rule_id_for(&rules, "chrome.exe"), 2);
        assert!(!has_dup_rules(&rules));
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "Reconnect2",
        );

        // Step 8: EnforceRules moves Chrome from Display 1 back to its owner Display 2!
        let target_idx = rule_id_for(&rules, "chrome.exe") - 1;
        let target_display = if wm.monitors()[target_idx].id == 101 {
            1
        } else {
            2
        };
        assert_eq!(target_display, 2);
        chrome_mon = target_display;
        record_step(
            &mut trace_steps,
            &wm,
            &monitor_cache,
            &rules,
            dumped_valid,
            chrome_mon,
            "EnforceRules",
        );

        if let Ok(trace_path) = std::env::var("KOMOREBI_TRACE_OUT") {
            let json = serde_json::to_string_pretty(&trace_steps)?;
            std::fs::write(trace_path, json)?;
        }

        drop(wm);
        let _ = std::fs::remove_file(sock_path);
        Ok(())
    }
}
