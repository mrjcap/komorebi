//! A record of the windows komorebi has cloaked, kept on disk.
//!
//! A daemon that is killed does not get to uncloak the windows it hid, and a window that is
//! cloaked looks the same to the next daemon as one on another virtual desktop or a suspended
//! app, so it cannot be told apart by looking at it. The next daemon uncloaks the windows that
//! the last one wrote down.

use crate::DATA_DIR;
use crate::WindowsApi;
use crate::com::SetCloak;
use crate::window::Window;

use std::cell::Cell;
use std::path::PathBuf;
use windows::Win32::Foundation::HWND;

thread_local! {
    static BATCH_DEPTH: Cell<usize> = const { Cell::new(0) };
    static BATCH_DIRTY: Cell<bool> = const { Cell::new(false) };
}

/// Defers `komorebi.cloaked.json` disk flushes across a multi-window hide/restore batch
/// (such as a workspace switch) so the record is written at most once on drop.
pub struct CloakRecordBatch;

impl CloakRecordBatch {
    #[must_use]
    pub fn enter() -> Self {
        BATCH_DEPTH.with(|d| d.set(d.get() + 1));
        Self
    }
}

impl Drop for CloakRecordBatch {
    fn drop(&mut self) {
        let should_flush = BATCH_DEPTH.with(|d| {
            let next = d.get().saturating_sub(1);
            d.set(next);
            if next == 0 {
                BATCH_DIRTY.with(|dirty| dirty.replace(false))
            } else {
                false
            }
        });
        if should_flush {
            let snapshot = crate::HIDDEN_HWNDS.lock().clone();
            write_record(&snapshot);
        }
    }
}

fn record_path() -> PathBuf {
    DATA_DIR.join("komorebi.cloaked.json")
}

fn write_record(hidden: &[isize]) {
    if cfg!(test) {
        return;
    }

    let path = record_path();
    let result = if hidden.is_empty() {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    } else {
        serde_json::to_string(hidden)
            .map_err(std::io::Error::other)
            .and_then(|json| std::fs::write(&path, json))
    };

    if let Err(error) = result {
        tracing::error!("could not record the cloaked windows: {error}");
    }
}

/// Write down the windows that are cloaked
///
/// Unit tests hide windows that are not real, and must not touch the record of a daemon that is
/// running
pub fn record(hidden: &[isize]) {
    if BATCH_DEPTH.with(|d| d.get() > 0) {
        BATCH_DIRTY.with(|dirty| dirty.set(true));
        return;
    }

    write_record(hidden);
}

fn parse(contents: &str) -> Vec<isize> {
    serde_json::from_str(contents).unwrap_or_default()
}

/// Of the recorded windows, the ones that are still there and are still cloaked
fn still_cloaked(recorded: Vec<isize>, is_cloaked: impl Fn(isize) -> bool) -> Vec<isize> {
    recorded
        .into_iter()
        .filter(|hwnd| is_cloaked(*hwnd))
        .collect()
}

/// Uncloak or restore the windows that a daemon that did not exit cleanly left hidden, before the
/// windows are looked for
pub fn uncloak_left_behind() {
    let path = record_path();
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return;
    };

    let left_behind = still_cloaked(parse(&contents), |hwnd| {
        WindowsApi::is_window(hwnd)
            && (WindowsApi::is_window_cloaked(hwnd).unwrap_or_default()
                || !Window::from(hwnd).is_visible())
    });

    for hwnd in left_behind {
        if WindowsApi::is_window_cloaked(hwnd).unwrap_or_default() {
            tracing::info!("uncloaking {hwnd}, which a previous run left cloaked");
            SetCloak(HWND(hwnd as *mut core::ffi::c_void), 1, 0);
        }
        if !Window::from(hwnd).is_visible() {
            tracing::info!("restoring {hwnd}, which a previous run left hidden");
            WindowsApi::restore_window(hwnd);
        }
    }

    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_that_cannot_be_read_names_no_windows() {
        assert!(parse("").is_empty());
        assert!(parse("{not json").is_empty());
        assert_eq!(parse("[12, 34]"), vec![12, 34]);
    }

    #[test]
    fn only_a_window_that_is_still_cloaked_is_left_behind() {
        let left = still_cloaked(vec![1, 2, 3], |hwnd| hwnd != 2);
        assert_eq!(left, vec![1, 3]);
    }

    #[test]
    fn cloak_record_batch_coalesces_nested_records_and_clears_dirty() {
        {
            let _outer = CloakRecordBatch::enter();
            assert_eq!(BATCH_DEPTH.with(Cell::get), 1);
            assert!(!BATCH_DIRTY.with(Cell::get));
            {
                let _inner = CloakRecordBatch::enter();
                assert_eq!(BATCH_DEPTH.with(Cell::get), 2);
                record(&[1, 2, 3]);
                assert!(BATCH_DIRTY.with(Cell::get));
            }
            assert_eq!(BATCH_DEPTH.with(Cell::get), 1);
            assert!(BATCH_DIRTY.with(Cell::get));
        }
        assert_eq!(BATCH_DEPTH.with(Cell::get), 0);
        assert!(!BATCH_DIRTY.with(Cell::get));
    }
}
