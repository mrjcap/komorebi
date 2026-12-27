use crate::WINDOWS_11;
use crate::WindowsApi;
use crate::border_manager::BORDER_OFFSET;
use crate::border_manager::BORDER_WIDTH;
use crate::border_manager::RenderTarget;
use crate::border_manager::STYLE;
use crate::border_manager::WindowKind;
use crate::border_manager::window_kind_colour;
use crate::core::BorderStyle;
use crate::core::Rect;
use crate::windows_api;
use crossbeam_utils::atomic::AtomicCell;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use windows::Win32::Foundation::FALSE;
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::TRUE;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U;
use windows::Win32::Graphics::Direct2D::Common::D2D1_ALPHA_MODE_PREMULTIPLIED;
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Direct2D::Common::D2D1_PIXEL_FORMAT;
use windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE;
use windows::Win32::Graphics::Direct2D::D2D1_BRUSH_PROPERTIES;
use windows::Win32::Graphics::Direct2D::D2D1_FACTORY_TYPE_MULTI_THREADED;
use windows::Win32::Graphics::Direct2D::D2D1_HWND_RENDER_TARGET_PROPERTIES;
use windows::Win32::Graphics::Direct2D::D2D1_PRESENT_OPTIONS_IMMEDIATELY;
use windows::Win32::Graphics::Direct2D::D2D1_RENDER_TARGET_PROPERTIES;
use windows::Win32::Graphics::Direct2D::D2D1_RENDER_TARGET_TYPE_DEFAULT;
use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
use windows::Win32::Graphics::Direct2D::D2D1CreateFactory;
use windows::Win32::Graphics::Direct2D::ID2D1Factory;
use windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush;
use windows::Win32::Graphics::Dwm::DWM_BB_BLURREGION;
use windows::Win32::Graphics::Dwm::DWM_BB_ENABLE;
use windows::Win32::Graphics::Dwm::DWM_BLURBEHIND;
use windows::Win32::Graphics::Dwm::DwmEnableBlurBehindWindow;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows::Win32::Graphics::Gdi::CreateRectRgn;
use windows::Win32::Graphics::Gdi::DeleteObject;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
use windows::Win32::UI::WindowsAndMessaging::DefWindowProcW;
use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
use windows::Win32::UI::WindowsAndMessaging::DispatchMessageW;
use windows::Win32::UI::WindowsAndMessaging::EVENT_OBJECT_DESTROY;
use windows::Win32::UI::WindowsAndMessaging::EVENT_OBJECT_LOCATIONCHANGE;
use windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA;
use windows::Win32::UI::WindowsAndMessaging::GetMessageW;
use windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics;
use windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW;
use windows::Win32::UI::WindowsAndMessaging::IDC_ARROW;
use windows::Win32::UI::WindowsAndMessaging::LoadCursorW;
use windows::Win32::UI::WindowsAndMessaging::MSG;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::Win32::UI::WindowsAndMessaging::PostQuitMessage;
use windows::Win32::UI::WindowsAndMessaging::SM_CXVIRTUALSCREEN;
use windows::Win32::UI::WindowsAndMessaging::SetCursor;
use windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW;
use windows::Win32::UI::WindowsAndMessaging::TranslateMessage;
use windows::Win32::UI::WindowsAndMessaging::WM_CREATE;
use windows::Win32::UI::WindowsAndMessaging::WM_DESTROY;
use windows::Win32::UI::WindowsAndMessaging::WM_NCDESTROY;
use windows::Win32::UI::WindowsAndMessaging::WM_PAINT;
use windows::Win32::UI::WindowsAndMessaging::WM_SETCURSOR;
use windows::Win32::UI::WindowsAndMessaging::WM_SHOWWINDOW;
use windows::Win32::UI::WindowsAndMessaging::WM_USER;
use windows::Win32::UI::WindowsAndMessaging::WM_WINDOWPOSCHANGED;
use windows::Win32::UI::WindowsAndMessaging::WNDCLASSW;
use windows_core::BOOL;
use windows_core::PCWSTR;
use windows_numerics::Matrix3x2;

/// Custom WM_USER message that tells the border window thread to call update_brushes() on itself,
/// avoiding a data race between the border manager thread and the border's message loop thread.
pub const WM_UPDATE_BRUSHES: u32 = WM_USER + 1;

/// Custom WM_USER message used to drive the border in lockstep with an active
/// movement animation. The receiving WndProc takes the newest rect the animation
/// has for it from `border_manager::take_animated_rect` and applies it as the
/// new tracked rect.
pub const WM_ANIMATE_RECT: u32 = WM_USER + 2;

/// Custom WM_USER message that tells the border window thread to invalidate its own window, so
/// that it is painted after the window has been shown, which is done on this thread too when
/// windows are handled asynchronously.
pub const WM_INVALIDATE: u32 = WM_USER + 3;

pub struct RenderFactory(ID2D1Factory);
unsafe impl Sync for RenderFactory {}
unsafe impl Send for RenderFactory {}

impl Deref for RenderFactory {
    type Target = ID2D1Factory;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[allow(clippy::expect_used)]
static RENDER_FACTORY: LazyLock<RenderFactory> = unsafe {
    LazyLock::new(|| {
        RenderFactory(
            D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_MULTI_THREADED, None)
                .expect("creating RENDER_FACTORY failed"),
        )
    })
};

static BRUSH_PROPERTIES: LazyLock<D2D1_BRUSH_PROPERTIES> =
    LazyLock::new(|| D2D1_BRUSH_PROPERTIES {
        opacity: 1.0,
        transform: Matrix3x2::identity(),
    });

/// Apply a new tracked rect to the border on its own message-loop thread.
/// Updates `window_rect`, calls `set_position`, and re-renders if size/position
/// changed. Used by both `EVENT_OBJECT_LOCATIONCHANGE` (real window movements)
/// and `WM_ANIMATE_RECT` (animation-driven movements while the source is cloaked).
fn apply_tracked_rect(border: &Border, rect: Rect) {
    let reference_hwnd = border.tracking_hwnd();
    // what was last drawn, and not `window_rect`, which the border manager sets from its
    // own thread to where it found the window, whether the border has been drawn there or not
    let drawn = border.render_state.lock().rendered_rect;
    border.set_window_rect(rect);

    if let Err(error) = border.set_position(&rect, reference_hwnd) {
        tracing::error!("failed to update border position {error}");
    }

    if !needs_redraw(&drawn, &rect) || border.is_destroying.load(Ordering::Acquire) {
        return;
    }

    let mut rs = border.render_state.lock();
    if border.is_destroying.load(Ordering::Acquire) {
        return;
    }

    let border_width = rs.width;
    let border_offset = rs.offset;
    let window_kind = border.window_kind();

    rs.rounded_rect.rect = D2D_RECT_F {
        left: (border_width / 2 - border_offset) as f32,
        top: (border_width / 2 - border_offset) as f32,
        right: (rect.right - border_width / 2 + border_offset) as f32,
        bottom: (rect.bottom - border_width / 2 + border_offset) as f32,
    };

    let rounded_rect = rs.rounded_rect;
    let style = match rs.style {
        BorderStyle::System => {
            if *WINDOWS_11 {
                BorderStyle::Rounded
            } else {
                BorderStyle::Square
            }
        }
        BorderStyle::Rounded => BorderStyle::Rounded,
        BorderStyle::Square => BorderStyle::Square,
    };

    let Some(render_target) = rs.render_target.as_ref() else {
        return;
    };
    let Some(brush) = rs.brushes.get(&window_kind) else {
        return;
    };

    let target_size = (rect.right.max(0) as u32, rect.bottom.max(0) as u32);
    let needs_resize = rs.target_size != target_size;

    unsafe {
        if needs_resize {
            let _ = render_target.Resize(&D2D_SIZE_U {
                width: target_size.0,
                height: target_size.1,
            });
        }

        render_target.BeginDraw();
        render_target.Clear(None);

        match style {
            BorderStyle::Rounded => {
                render_target.DrawRoundedRectangle(&rounded_rect, brush, border_width as f32, None);
            }
            BorderStyle::Square => {
                render_target.DrawRectangle(&rounded_rect.rect, brush, border_width as f32, None);
            }
            _ => {}
        }

        let _ = render_target.EndDraw(None, None);
    }

    rs.target_size = target_size;
    rs.rendered_rect = rect;
}

/// Whether a border that was last drawn around `drawn` is to be drawn again for a window that
/// is at `rect`
fn needs_redraw(drawn: &Rect, rect: &Rect) -> bool {
    !(rect.is_same_size_as(drawn) && rect.has_same_position_as(drawn))
}

pub extern "system" fn border_hwnds(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let hwnds = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
    let hwnd = hwnd.0 as isize;

    if let Ok(class) = WindowsApi::real_window_class_w(hwnd)
        && class.starts_with("komoborder")
    {
        hwnds.push(hwnd);
    }

    true.into()
}

#[derive(Debug)]
struct BorderRenderState {
    render_target: Option<RenderTarget>,
    /// The rect that the border was last drawn around: nothing is drawn again for a window that
    /// is where it was drawn, whatever `window_rect` says
    rendered_rect: Rect,
    /// Last pixel size passed to `ID2D1HwndRenderTarget::Resize` so pure moves and color changes
    /// avoid reallocating the DXGI swap-chain backbuffer.
    target_size: (u32, u32),
    style: BorderStyle,
    width: i32,
    offset: i32,
    brush_properties: D2D1_BRUSH_PROPERTIES,
    rounded_rect: D2D1_ROUNDED_RECT,
    brushes: HashMap<WindowKind, ID2D1SolidColorBrush>,
}

// D2D1 factory is created with `D2D1_FACTORY_TYPE_MULTI_THREADED` and all D2D
// accesses are serialized by `Border::render_state` mutex.
unsafe impl Send for BorderRenderState {}

#[derive(Debug)]
pub struct Border {
    hwnd: AtomicIsize,
    pub id: String,
    monitor_idx: Mutex<Option<usize>>,
    tracking_hwnd: AtomicIsize,
    window_rect: Mutex<Rect>,
    window_kind: AtomicCell<WindowKind>,
    pub is_destroying: AtomicBool,
    /// Set when `WM_INVALIDATE` arrives before an async `SWP_SHOWWINDOW` makes this border
    /// visible, so `WM_WINDOWPOSCHANGED` / `WM_SHOWWINDOW` replays `InvalidateRect` once visible.
    pending_invalidate: AtomicBool,
    render_state: Mutex<BorderRenderState>,
}

/// Owned handle to a heap-allocated `Border` shared safely with its Win32 message-loop thread.
///
/// The border window thread retains its own `Arc<Border>` for the entire duration of its
/// `GetMessageW` loop and clears `GWLP_USERDATA` in `WM_DESTROY` / `WM_NCDESTROY` before exiting,
/// guaranteeing that `Border` is never stack-allocated behind a forged `Box` and is freed on the
/// heap strictly after both the manager handle and window thread have finished using it.
#[derive(Debug)]
pub struct BorderHandle(Arc<Border>);

impl BorderHandle {
    pub(crate) fn from_arc(border: Arc<Border>) -> Self {
        Self(border)
    }
}

impl Deref for BorderHandle {
    type Target = Border;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for BorderHandle {
    fn drop(&mut self) {
        if !self.0.is_destroying.swap(true, Ordering::AcqRel) {
            let hwnd = self.0.raw_hwnd();
            if hwnd != 0 {
                let _ = WindowsApi::close_window(hwnd);
            }
        }
    }
}

impl From<isize> for Border {
    fn from(value: isize) -> Self {
        Self {
            hwnd: AtomicIsize::new(value),
            id: String::new(),
            monitor_idx: Mutex::new(None),
            tracking_hwnd: AtomicIsize::new(0),
            window_rect: Mutex::new(Rect::default()),
            window_kind: AtomicCell::new(WindowKind::Unfocused),
            is_destroying: AtomicBool::new(false),
            pending_invalidate: AtomicBool::new(false),
            render_state: Mutex::new(BorderRenderState {
                render_target: None,
                rendered_rect: Rect::default(),
                target_size: (0, 0),
                style: STYLE.load(),
                width: BORDER_WIDTH.load(Ordering::Relaxed),
                offset: BORDER_OFFSET.load(Ordering::Relaxed),
                brush_properties: D2D1_BRUSH_PROPERTIES::default(),
                rounded_rect: D2D1_ROUNDED_RECT::default(),
                brushes: HashMap::new(),
            }),
        }
    }
}

impl Border {
    pub fn raw_hwnd(&self) -> isize {
        self.hwnd.load(Ordering::Acquire)
    }

    pub fn hwnd(&self) -> HWND {
        HWND(windows_api::as_ptr!(self.raw_hwnd()))
    }

    pub fn tracking_hwnd(&self) -> isize {
        self.tracking_hwnd.load(Ordering::Acquire)
    }

    pub fn set_tracking_hwnd(&self, hwnd: isize) {
        self.tracking_hwnd.store(hwnd, Ordering::Release);
    }

    pub fn monitor_idx(&self) -> Option<usize> {
        *self.monitor_idx.lock()
    }

    pub fn set_monitor_idx(&self, idx: Option<usize>) {
        *self.monitor_idx.lock() = idx;
    }

    pub fn window_kind(&self) -> WindowKind {
        self.window_kind.load()
    }

    pub fn set_window_kind(&self, kind: WindowKind) {
        self.window_kind.store(kind);
    }

    pub fn window_rect(&self) -> Rect {
        *self.window_rect.lock()
    }

    pub fn set_window_rect(&self, rect: Rect) {
        *self.window_rect.lock() = rect;
    }

    pub fn create(
        id: &str,
        tracking_hwnd: isize,
        monitor_idx: usize,
    ) -> color_eyre::Result<BorderHandle> {
        let name: Vec<u16> = format!("komoborder-{id}\0").encode_utf16().collect();
        let class_name = PCWSTR(name.as_ptr());

        let h_module = WindowsApi::module_handle_w()?;

        let window_class = WNDCLASSW {
            hInstance: h_module.into(),
            lpszClassName: class_name,
            lpfnWndProc: Some(Self::callback),
            hbrBackground: WindowsApi::create_solid_brush(0),
            ..Default::default()
        };

        let _ = WindowsApi::register_class_w(&window_class);

        let (border_sender, border_receiver) = mpsc::channel::<color_eyre::Result<BorderHandle>>();

        let instance = h_module.0 as isize;
        let container_id = id.to_owned();
        std::thread::spawn(move || {
            let border = Arc::new(Self {
                hwnd: AtomicIsize::new(0),
                id: container_id,
                monitor_idx: Mutex::new(Some(monitor_idx)),
                tracking_hwnd: AtomicIsize::new(tracking_hwnd),
                window_rect: Mutex::new(WindowsApi::window_rect(tracking_hwnd).unwrap_or_default()),
                window_kind: AtomicCell::new(WindowKind::Unfocused),
                is_destroying: AtomicBool::new(false),
                pending_invalidate: AtomicBool::new(false),
                render_state: Mutex::new(BorderRenderState {
                    render_target: None,
                    rendered_rect: Rect::default(),
                    target_size: (0, 0),
                    style: STYLE.load(),
                    width: BORDER_WIDTH.load(Ordering::Relaxed),
                    offset: BORDER_OFFSET.load(Ordering::Relaxed),
                    brush_properties: Default::default(),
                    rounded_rect: Default::default(),
                    brushes: HashMap::new(),
                }),
            });

            // `border` lives on the heap behind `Arc` for the entire lifetime of this thread.
            // `GWLP_USERDATA` receives `Arc::as_ptr(&border)` and is cleared before this thread
            // drops `border`.
            let border_pointer = Arc::as_ptr(&border);
            let hwnd = match WindowsApi::create_border_window(
                PCWSTR(name.as_ptr()),
                instance,
                border_pointer,
            ) {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    let _ = border_sender.send(Err(error));
                    return;
                }
            };

            border.hwnd.store(hwnd, Ordering::Release);

            // I have literally no idea, apparently this is to get rid of the black pixels
            // around the edges of rounded corners? @lukeyou05 borrowed this from PowerToys
            unsafe {
                let pos: i32 = -GetSystemMetrics(SM_CXVIRTUALSCREEN) - 8;
                let hrgn = CreateRectRgn(pos, 0, pos + 1, 1);
                let mut bh: DWM_BLURBEHIND = Default::default();
                if !hrgn.is_invalid() {
                    bh = DWM_BLURBEHIND {
                        dwFlags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
                        fEnable: TRUE,
                        hRgnBlur: hrgn,
                        fTransitionOnMaximized: FALSE,
                    };
                }

                let _ = DwmEnableBlurBehindWindow(border.hwnd(), &bh);
                if !hrgn.is_invalid() {
                    let _ = DeleteObject(hrgn.into());
                }
            }

            if let Err(error) = border.update_brushes() {
                unsafe {
                    SetWindowLongPtrW(border.hwnd(), GWLP_USERDATA, 0);
                    let _ = DestroyWindow(border.hwnd());
                }
                let _ = border_sender.send(Err(error));
                return;
            }

            let handle = BorderHandle::from_arc(Arc::clone(&border));
            if border_sender.send(Ok(handle)).is_err() {
                unsafe {
                    SetWindowLongPtrW(border.hwnd(), GWLP_USERDATA, 0);
                    let _ = DestroyWindow(border.hwnd());
                }
                return;
            }

            let mut msg: MSG = MSG::default();

            loop {
                unsafe {
                    if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        tracing::debug!("border window event processing thread shutdown");
                        break;
                    };
                    // TODO: error handling
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            // Defensive barrier: ensure GWLP_USERDATA is cleared before dropping this thread's Arc.
            unsafe {
                SetWindowLongPtrW(border.hwnd(), GWLP_USERDATA, 0);
            }
            drop(border);
        });

        let border = border_receiver.recv()??;
        tracing::trace!(
            "border {}: created for {id} to track {tracking_hwnd}",
            border.raw_hwnd()
        );

        Ok(border)
    }

    pub fn update_brushes(&self) -> color_eyre::Result<()> {
        let kinds = [
            WindowKind::Single,
            WindowKind::Stack,
            WindowKind::Monocle,
            WindowKind::Unfocused,
            WindowKind::Floating,
            WindowKind::UnfocusedLocked,
        ];

        // Fast path: reuse existing D2D render target and update solid brush colors in-place
        // instead of recreating the DXGI swap-chain target on ForceUpdate/config tweaks.
        {
            let mut rs = self.render_state.lock();
            if rs.render_target.is_some() && rs.brushes.len() == kinds.len() {
                for window_kind in kinds {
                    let color = window_kind_colour(window_kind);
                    let color = D2D1_COLOR_F {
                        r: ((color & 0xFF) as f32) / 255.0,
                        g: (((color >> 8) & 0xFF) as f32) / 255.0,
                        b: (((color >> 16) & 0xFF) as f32) / 255.0,
                        a: 1.0,
                    };
                    if let Some(brush) = rs.brushes.get(&window_kind) {
                        unsafe {
                            brush.SetColor(&color);
                        }
                    }
                }
                let radius = 8.0 + rs.width as f32 / 2.0;
                rs.rounded_rect.radiusX = radius;
                rs.rounded_rect.radiusY = radius;
                return Ok(());
            }
        }

        let hwnd_render_target_properties = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd: HWND(windows_api::as_ptr!(self.raw_hwnd())),
            pixelSize: Default::default(),
            presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY,
        };

        let render_target_properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_UNKNOWN,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };

        match unsafe {
            RENDER_FACTORY
                .CreateHwndRenderTarget(&render_target_properties, &hwnd_render_target_properties)
        } {
            Ok(render_target) => unsafe {
                let mut rs = self.render_state.lock();
                rs.brush_properties = *BRUSH_PROPERTIES.deref();
                let brush_properties = rs.brush_properties;
                for window_kind in kinds {
                    let color = window_kind_colour(window_kind);
                    let color = D2D1_COLOR_F {
                        r: ((color & 0xFF) as f32) / 255.0,
                        g: (((color >> 8) & 0xFF) as f32) / 255.0,
                        b: (((color >> 16) & 0xFF) as f32) / 255.0,
                        a: 1.0,
                    };

                    if let Ok(brush) =
                        render_target.CreateSolidColorBrush(&color, Some(&brush_properties))
                    {
                        rs.brushes.insert(window_kind, brush);
                    }
                }

                render_target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

                rs.render_target = Some(RenderTarget(render_target));
                rs.target_size = (0, 0);

                rs.rounded_rect = {
                    let radius = 8.0 + rs.width as f32 / 2.0;
                    D2D1_ROUNDED_RECT {
                        rect: Default::default(),
                        radiusX: radius,
                        radiusY: radius,
                    }
                };

                Ok(())
            },
            Err(error) => Err(error.into()),
        }
    }

    pub fn destroy(&self) -> color_eyre::Result<()> {
        // signal that we're destroying - prevents new render operations from starting;
        // PostMessageW(WM_CLOSE) is FIFO-ordered behind any in-flight WndProc paint on this HWND's
        // message-loop thread, so no blocking sleep is needed here.
        self.is_destroying.store(true, Ordering::Release);

        // WM_DESTROY will clear GWLP_USERDATA and drop the render target before D2D
        // frees its internal HwndPresenter during WM_NCDESTROY
        WindowsApi::close_window(self.raw_hwnd())
    }

    /// Post a message to the border's own message loop thread requesting a brush update.
    /// This ensures update_brushes() always runs on the window thread that owns the D2D
    /// render target, preventing a data race with concurrent WndProc render operations.
    pub fn request_brush_update(&self) {
        let _ = unsafe {
            PostMessageW(
                Option::from(self.hwnd()),
                WM_UPDATE_BRUSHES,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }

    pub fn set_position(&self, rect: &Rect, reference_hwnd: isize) -> color_eyre::Result<()> {
        let (width, offset) = {
            let rs = self.render_state.lock();
            (rs.width, rs.offset)
        };
        let mut rect = *rect;
        rect.add_margin(width);
        rect.add_padding(-offset);

        // a border that is held is put where it is to be and left hidden: it is
        // shown along with its window, not when it is created
        let show = !crate::border_manager::is_held(reference_hwnd);
        let hwnd = self.raw_hwnd();
        tracing::trace!("border {hwnd}: set to {rect:?} above {reference_hwnd}, shown: {show}");
        WindowsApi::set_border_pos(hwnd, &rect, reference_hwnd, show)?;
        tracing::trace!("border {hwnd}: put in place");

        Ok(())
    }

    // this triggers WM_PAINT in the callback below, from the thread of the border's window: a
    // window that is shown asynchronously is shown by that thread, and what is invalidated before
    // it is shown is not painted when it is, as the show does not redraw it
    pub fn invalidate(&self) {
        let _ = unsafe {
            PostMessageW(
                Option::from(self.hwnd()),
                WM_INVALIDATE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }

    pub extern "system" fn callback(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            match message {
                WM_SETCURSOR => match LoadCursorW(None, IDC_ARROW) {
                    Ok(cursor) => {
                        SetCursor(Some(cursor));
                        LRESULT(0)
                    }
                    Err(error) => {
                        tracing::error!("{error}");
                        LRESULT(1)
                    }
                },
                WM_CREATE => {
                    let mut border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;

                    if border_pointer.is_null() {
                        let create_struct: *mut CREATESTRUCTW = lparam.0 as *mut _;
                        border_pointer = (*create_struct).lpCreateParams as *const _;
                        SetWindowLongPtrW(window, GWLP_USERDATA, border_pointer as _);
                    }

                    LRESULT(0)
                }
                EVENT_OBJECT_DESTROY => {
                    let border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;

                    if border_pointer.is_null() {
                        return LRESULT(0);
                    }

                    // we don't actually want to destroy the window here, just hide it for quicker
                    // visual feedback to the user; the actual destruction will be handled by the
                    // core border manager loop
                    WindowsApi::hide_window(window.0 as isize);
                    LRESULT(0)
                }
                EVENT_OBJECT_LOCATIONCHANGE => {
                    let border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;

                    if border_pointer.is_null() {
                        return LRESULT(0);
                    }

                    let border = &*border_pointer;
                    if border.is_destroying.load(Ordering::Acquire) {
                        return LRESULT(0);
                    }

                    let reference_hwnd = border.tracking_hwnd();

                    // The window is hidden while a ghost stands in for it, and
                    // is not where the ghost is, which is where the border
                    // belongs: the animation moves it.
                    if crate::border_manager::leaves_border_alone(reference_hwnd) {
                        tracing::trace!(
                            "border: left the border of hwnd {reference_hwnd} to its ghost's animation"
                        );
                        return LRESULT(0);
                    }

                    let rect = WindowsApi::window_rect(reference_hwnd).unwrap_or_default();
                    apply_tracked_rect(border, rect);
                    LRESULT(0)
                }
                WM_ANIMATE_RECT => {
                    // The newest rect there is, which is all there is to draw
                    // if the animation sent more than one since the last time.
                    let Some(rect) = crate::border_manager::take_animated_rect(window.0 as isize)
                    else {
                        return LRESULT(0);
                    };

                    let border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;

                    if border_pointer.is_null() {
                        return LRESULT(0);
                    }

                    let border = &*border_pointer;
                    if border.is_destroying.load(Ordering::Acquire) {
                        return LRESULT(0);
                    }

                    apply_tracked_rect(border, rect);
                    LRESULT(0)
                }
                WM_PAINT => {
                    tracing::trace!("border {}: WM_PAINT", window.0 as isize);
                    let rect = match WindowsApi::window_rect(window.0 as isize) {
                        Ok(rect) => rect,
                        Err(error) => {
                            tracing::trace!(
                                "border {}: not painted, its own rect cannot be read: {error}",
                                window.0 as isize
                            );
                            return LRESULT(0);
                        }
                    };
                    {
                        let border_pointer: *const Border =
                            GetWindowLongPtrW(window, GWLP_USERDATA) as _;

                        if border_pointer.is_null() {
                            tracing::trace!(
                                "border {}: not painted, it has no border data",
                                window.0 as isize
                            );
                            return LRESULT(0);
                        }

                        let border = &*border_pointer;
                        if border.is_destroying.load(Ordering::Acquire) {
                            tracing::trace!(
                                "border {}: not painted, it is being destroyed",
                                window.0 as isize
                            );
                            return LRESULT(0);
                        }

                        let reference_hwnd = border.tracking_hwnd();

                        // Update position to update the ZOrder
                        let border_window_rect = border.window_rect();

                        tracing::trace!("updating border position");
                        if let Err(error) = border.set_position(&border_window_rect, reference_hwnd)
                        {
                            tracing::error!("failed to update border position {error}");
                        }

                        let mut rs = border.render_state.lock();
                        if rs.render_target.is_none() {
                            tracing::trace!(
                                "border {}: not painted, it has no render target",
                                window.0 as isize
                            );
                        }

                        if rs.render_target.is_some() {
                            // double-check destruction flag before rendering
                            if border.is_destroying.load(Ordering::Acquire) {
                                tracing::trace!(
                                    "border {}: not painted, it is being destroyed",
                                    window.0 as isize
                                );
                                return LRESULT(0);
                            }

                            let border_width = BORDER_WIDTH.load(Ordering::Relaxed);
                            let border_offset = BORDER_OFFSET.load(Ordering::Relaxed);
                            rs.width = border_width;
                            rs.offset = border_offset;

                            rs.rounded_rect.rect = D2D_RECT_F {
                                left: (border_width / 2 - border_offset) as f32,
                                top: (border_width / 2 - border_offset) as f32,
                                right: (rect.right - border_width / 2 + border_offset) as f32,
                                bottom: (rect.bottom - border_width / 2 + border_offset) as f32,
                            };

                            rs.style = STYLE.load();
                            let rounded_rect = rs.rounded_rect;
                            let style = match rs.style {
                                BorderStyle::System => {
                                    if *WINDOWS_11 {
                                        BorderStyle::Rounded
                                    } else {
                                        BorderStyle::Square
                                    }
                                }
                                BorderStyle::Rounded => BorderStyle::Rounded,
                                BorderStyle::Square => BorderStyle::Square,
                            };

                            let window_kind = border.window_kind();
                            if !rs.brushes.contains_key(&window_kind) {
                                tracing::trace!(
                                    "border {}: not painted, it has no brush for {window_kind:?}",
                                    window.0 as isize
                                );
                            }

                            let target_size = (rect.right.max(0) as u32, rect.bottom.max(0) as u32);
                            let needs_resize = rs.target_size != target_size;
                            if let (Some(render_target), Some(brush)) =
                                (rs.render_target.as_ref(), rs.brushes.get(&window_kind))
                            {
                                if needs_resize {
                                    let _ = render_target.Resize(&D2D_SIZE_U {
                                        width: target_size.0,
                                        height: target_size.1,
                                    });
                                }

                                tracing::trace!(
                                    "border {}: painting {window_kind:?}",
                                    window.0 as isize
                                );
                                render_target.BeginDraw();
                                render_target.Clear(None);

                                match style {
                                    BorderStyle::Rounded => {
                                        render_target.DrawRoundedRectangle(
                                            &rounded_rect,
                                            brush,
                                            border_width as f32,
                                            None,
                                        );
                                    }
                                    BorderStyle::Square => {
                                        render_target.DrawRectangle(
                                            &rounded_rect.rect,
                                            brush,
                                            border_width as f32,
                                            None,
                                        );
                                    }
                                    _ => {}
                                }

                                let _ = render_target.EndDraw(None, None);
                                rs.target_size = target_size;
                            }
                        }
                    }
                    let _ = ValidateRect(Option::from(window), None);
                    LRESULT(0)
                }
                WM_INVALIDATE => {
                    let border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;
                    if WindowsApi::is_window_visible(window.0 as isize) {
                        if !border_pointer.is_null() {
                            (*border_pointer)
                                .pending_invalidate
                                .store(false, Ordering::Release);
                        }
                        let _ = InvalidateRect(Option::from(window), None, false);
                    } else if !border_pointer.is_null() {
                        // In Async window handling mode, `PostMessageW(WM_INVALIDATE)` can run
                        // before `SetWindowPos(..., SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS)` sets
                        // WS_VISIBLE. Defer invalidation until visibility completes.
                        (*border_pointer)
                            .pending_invalidate
                            .store(true, Ordering::Release);
                    }
                    LRESULT(0)
                }
                WM_WINDOWPOSCHANGED => {
                    let result = DefWindowProcW(window, message, wparam, lparam);
                    let border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;
                    if !border_pointer.is_null() {
                        let border = &*border_pointer;
                        if !border.is_destroying.load(Ordering::Acquire)
                            && WindowsApi::is_window_visible(window.0 as isize)
                            && border.pending_invalidate.swap(false, Ordering::AcqRel)
                        {
                            let _ = InvalidateRect(Option::from(window), None, false);
                        }
                    }
                    result
                }
                WM_SHOWWINDOW => {
                    let result = DefWindowProcW(window, message, wparam, lparam);
                    if wparam.0 != 0 {
                        let border_pointer: *const Border =
                            GetWindowLongPtrW(window, GWLP_USERDATA) as _;
                        if !border_pointer.is_null() {
                            let border = &*border_pointer;
                            if !border.is_destroying.load(Ordering::Acquire)
                                && border.pending_invalidate.load(Ordering::Acquire)
                            {
                                border.invalidate();
                            }
                        }
                    }
                    result
                }
                WM_UPDATE_BRUSHES => {
                    let border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;
                    if border_pointer.is_null() {
                        return LRESULT(0);
                    }
                    let border = &*border_pointer;
                    if border.is_destroying.load(Ordering::Acquire) {
                        return LRESULT(0);
                    }
                    if let Err(error) = border.update_brushes() {
                        tracing::error!("failed to update brushes: {error}");
                    }
                    border.invalidate();
                    LRESULT(0)
                }
                WM_DESTROY => {
                    let border_pointer: *const Border =
                        GetWindowLongPtrW(window, GWLP_USERDATA) as _;
                    if !border_pointer.is_null() {
                        let border = &*border_pointer;
                        border.is_destroying.store(true, Ordering::Release);
                        let mut rs = border.render_state.lock();
                        rs.render_target = None;
                        rs.brushes.clear();
                        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                    }
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                    DefWindowProcW(window, message, wparam, lparam)
                }
                _ => DefWindowProcW(window, message, wparam, lparam),
            }
        }
    }
}

/// Tell a border, from any thread, that the animation has a rect for it to
/// draw, which it takes with `border_manager::take_animated_rect`.
pub fn post_animated_rect(border_hwnd: isize) {
    let _ = unsafe {
        PostMessageW(
            Option::from(HWND(border_hwnd as *mut std::ffi::c_void)),
            WM_ANIMATE_RECT,
            WPARAM(0),
            LPARAM(0),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> Rect {
        Rect {
            left,
            top,
            right: width,
            bottom: height,
        }
    }

    #[test]
    fn a_border_is_drawn_again_for_a_window_that_is_not_where_it_was_drawn() {
        let drawn = rect(1310, 37, 2500, 2086);

        assert!(!needs_redraw(&drawn, &rect(1310, 37, 2500, 2086)));
        assert!(needs_redraw(&drawn, &rect(1210, 37, 2700, 2086)), "bigger");
        assert!(needs_redraw(&drawn, &rect(1210, 37, 2500, 2086)), "moved");
        assert!(needs_redraw(&drawn, &rect(1310, 37, 2500, 2000)), "shorter");

        // a border that has been drawn nowhere is drawn for every window
        assert!(needs_redraw(&Rect::default(), &drawn));
    }

    /// Whether a border that is made and shown the way the border manager does is painted
    #[allow(clippy::expect_used)]
    fn is_painted(handling: crate::WindowHandlingBehaviour) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::CreateWindowExW;
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
        use windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE;
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;
        use windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE;
        use windows::core::w;

        let tracked = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("komorebi-border-test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                200,
                200,
                400,
                300,
                None,
                None,
                None,
                None,
            )
        }
        .expect("a window to put a border around");

        let tracked_hwnd = tracked.0 as isize;
        let previous = crate::WINDOW_HANDLING_BEHAVIOUR.load();
        crate::WINDOW_HANDLING_BEHAVIOUR.store(handling);

        let border =
            Border::create("komorebi-border-test", tracked_hwnd, 0).expect("a border to paint");
        let rect = rect(200, 200, 400, 300);
        border.set_window_rect(rect);

        // as the border manager makes a border for a window
        border
            .set_position(&rect, tracked_hwnd)
            .expect("a border to put in place");
        border.invalidate();

        std::thread::sleep(std::time::Duration::from_millis(500));

        // the paint sizes what it draws to its window, which it does for nothing else
        let painted = border.render_state.lock().rounded_rect.rect.right > 0.0;

        crate::WINDOW_HANDLING_BEHAVIOUR.store(previous);

        let _ = border.destroy();
        drop(border);
        unsafe {
            let _ = DestroyWindow(tracked);
        }

        painted
    }

    #[test]
    fn lamport_replay_b1_border_heap_ownership_drop_safety() {
        let shared = Arc::new(Border::from(0));
        let weak = Arc::downgrade(&shared);
        let handle = BorderHandle::from_arc(Arc::clone(&shared));

        assert_eq!(Arc::strong_count(&shared), 2);
        handle.set_window_kind(WindowKind::Floating);
        handle.set_tracking_hwnd(1234);
        handle.set_monitor_idx(Some(1));
        handle.set_window_rect(rect(10, 20, 300, 400));

        // Simulate concurrent reads on the border's WndProc thread while manager drops its handle.
        let worker = std::thread::spawn(move || {
            assert_eq!(shared.window_kind(), WindowKind::Floating);
            assert_eq!(shared.tracking_hwnd(), 1234);
            assert_eq!(shared.monitor_idx(), Some(1));
            assert_eq!(shared.window_rect(), rect(10, 20, 300, 400));
            // Keep worker Arc alive until manager drops its BorderHandle
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(
                shared.is_destroying.load(Ordering::Acquire),
                "Dropping BorderHandle must signal is_destroying for the worker thread"
            );
            assert_eq!(Arc::strong_count(&shared), 1);
            drop(shared);
        });

        drop(handle);
        assert!(worker.join().is_ok());
        assert_eq!(
            weak.strong_count(),
            0,
            "Border must be heap-freed once both handle and worker thread exit"
        );
    }

    #[test]
    #[ignore = "needs a real desktop to paint on"]
    fn a_new_border_is_painted_when_windows_are_handled_synchronously() {
        assert!(is_painted(crate::WindowHandlingBehaviour::Sync));
    }

    #[test]
    #[ignore = "needs a real desktop to paint on"]
    fn a_new_border_is_painted_when_windows_are_handled_asynchronously() {
        assert!(is_painted(crate::WindowHandlingBehaviour::Async));
    }
}
