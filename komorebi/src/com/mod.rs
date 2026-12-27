// This code is largely taken verbatim from this repository: https://github.com/Ciantic/AltTabAccessor
// which the author Jari Pennanen (Ciantic) has kindly made available with the MIT license, available
// in full here: https://github.com/Ciantic/AltTabAccessor/blob/main/LICENSE.txt

mod interfaces;

use interfaces::CLSID_ImmersiveShell;
use interfaces::IApplicationViewCollection;
use interfaces::IServiceProvider;

use std::cell::RefCell;
use std::ffi::c_void;

use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::System::Com::CoCreateInstance;
use windows::Win32::System::Com::CoInitializeEx;
use windows::Win32::System::Com::CoUninitialize;
use windows_core::Interface;

struct ComInit {
    owns_init: bool,
}

impl ComInit {
    pub fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let owns_init = hr.is_ok();
        if !owns_init && hr != RPC_E_CHANGED_MODE {
            tracing::error!("CoInitializeEx failed with HRESULT {hr:?}");
        }
        Self { owns_init }
    }
}

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.owns_init {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

thread_local! {
    static COM_INIT: ComInit = ComInit::new();
    static VIEW_COLLECTION: RefCell<Option<IApplicationViewCollection>> = const { RefCell::new(None) };
}

fn create_iapplication_view_collection() -> Option<IApplicationViewCollection> {
    let provider: IServiceProvider =
        unsafe { CoCreateInstance(&CLSID_ImmersiveShell, None, CLSCTX_ALL) }.ok()?;
    let mut obj = std::ptr::null_mut::<c_void>();
    unsafe {
        if provider
            .query_service(
                &IApplicationViewCollection::IID,
                &IApplicationViewCollection::IID,
                &mut obj,
            )
            .is_err()
        {
            return None;
        }
    }

    if obj.is_null() {
        return None;
    }

    Some(unsafe { IApplicationViewCollection::from_raw(obj) })
}

fn with_view_collection<T>(
    f: impl Fn(&IApplicationViewCollection) -> Result<T, windows_core::HRESULT>,
) -> Option<T> {
    COM_INIT.with(|_| {
        VIEW_COLLECTION.with(|slot| {
            if slot.borrow().is_none() {
                *slot.borrow_mut() = create_iapplication_view_collection();
            }

            let first_attempt = {
                let guard = slot.borrow();
                guard.as_ref().map(&f)
            };

            match first_attempt {
                Some(Ok(val)) => Some(val),
                Some(Err(hr)) if is_rpc_disconnect(hr) => {
                    // explorer.exe may have restarted; invalidate cached proxy and retry once
                    *slot.borrow_mut() = create_iapplication_view_collection();
                    let guard = slot.borrow();
                    guard.as_ref().and_then(|vc| f(vc).ok())
                }
                _ => None,
            }
        })
    })
}

const fn is_rpc_disconnect(hr: windows_core::HRESULT) -> bool {
    // RPC_E_DISCONNECTED (0x80010108), RPC_E_SERVER_DIED (0x80010007),
    // RPC_E_SERVER_DIED_DNE (0x80010012), RPC_S_SERVER_UNAVAILABLE (0x800706BA)
    matches!(
        hr.0 as u32,
        0x8001_0108 | 0x8001_0007 | 0x8001_0012 | 0x8007_06BA
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn SetCloak(hwnd: HWND, cloak_type: u32, flags: i32) {
    let view = with_view_collection(|view_collection| {
        let mut view = None;
        let hr = unsafe { view_collection.get_view_for_hwnd(hwnd, &mut view) };
        if hr.is_ok() { Ok(view) } else { Err(hr) }
    })
    .flatten();

    match view {
        None => {
            tracing::error!("no view was found for {}", hwnd.0 as isize);
        }
        Some(view) => unsafe {
            if view.set_cloak(cloak_type, flags).is_err() {
                tracing::error!(
                    "could not change the cloaking status for hwnd {} due to os error: {}",
                    hwnd.0 as isize,
                    std::io::Error::last_os_error()
                );
            }
        },
    }
}
