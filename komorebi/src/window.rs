use crate::AnimationStyle;
use crate::FLOATING_APPLICATIONS;
use crate::FLOATING_WINDOW_TOGGLE_ASPECT_RATIO;
use crate::HIDDEN_HWNDS;
use crate::HIDING_BEHAVIOUR;
use crate::IGNORE_IDENTIFIERS;
use crate::LAYERED_WHITELIST;
use crate::MANAGE_IDENTIFIERS;
use crate::NO_TITLEBAR;
use crate::PERMAIGNORE_CLASSES;
use crate::REGEX_IDENTIFIERS;
use crate::SLOW_APPLICATION_COMPENSATION_TIME;
use crate::SLOW_APPLICATION_IDENTIFIERS;
use crate::WSL2_UI_PROCESSES;
use crate::animation::ANIMATION_DURATION_GLOBAL;
use crate::animation::ANIMATION_DURATION_PER_ANIMATION;
use crate::animation::ANIMATION_ENABLED_GLOBAL;
use crate::animation::ANIMATION_ENABLED_PER_ANIMATION;
use crate::animation::ANIMATION_MANAGER;
use crate::animation::ANIMATION_STYLE_GLOBAL;
use crate::animation::ANIMATION_STYLE_PER_ANIMATION;
use crate::animation::AnimationEngine;
use crate::animation::RenderDispatcher;
use crate::animation::ghost_dispatcher::GhostDispatcher;
use crate::animation::lerp::Lerp;
use crate::animation::prefix::AnimationPrefix;
use crate::animation::prefix::new_animation_key;
use crate::animation::transition;
use crate::border_manager;
use crate::cloaked;
use crate::com::SetCloak;
use crate::core::ApplicationIdentifier;
use crate::core::HidingBehaviour;
use crate::core::Rect;
use crate::core::config_generation::IdWithIdentifier;
use crate::core::config_generation::MatchingRule;
use crate::core::config_generation::MatchingStrategy;
use crate::live_resize;
use crate::styles::ExtendedWindowStyle;
use crate::styles::WindowStyle;
use crate::transparency_manager;
use crate::window_manager_event::WindowManagerEvent;
use crate::windows_api;
use crate::windows_api::WindowsApi;
use color_eyre::eyre;
use color_eyre::eyre::OptionExt;
use crossbeam_utils::atomic::AtomicConsume;
use lazy_static::lazy_static;
use parking_lot::Mutex;
use regex::Regex;
use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;
use serde::ser::SerializeStruct;
use std::collections::HashMap;
use std::collections::HashSet;
use std::convert::TryFrom;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fmt::Write as _;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use strum::Display;
use strum::EnumString;
use windows::Win32::Foundation::HWND;

pub static MINIMUM_WIDTH: AtomicI32 = AtomicI32::new(0);

#[derive(Default)]
struct WindowMeta {
    exe: Option<String>,
    path: Option<String>,
    class: Option<String>,
}

lazy_static! {
    static ref WINDOW_META_CACHE: Mutex<HashMap<(isize, u32), WindowMeta>> =
        Mutex::new(HashMap::new());
    static ref SLOW_APP_COMPENSATED: Mutex<HashSet<isize>> = Mutex::new(HashSet::new());
}

pub fn evict_meta_cache(hwnd: isize) {
    WINDOW_META_CACHE.lock().retain(|&(h, _), _| h != hwnd);
    SLOW_APP_COMPENSATED.lock().remove(&hwnd);
}
pub static MINIMUM_HEIGHT: AtomicI32 = AtomicI32::new(0);

#[derive(Debug, Default, Clone, Copy, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Window {
    pub hwnd: isize,
}

impl From<isize> for Window {
    fn from(value: isize) -> Self {
        Self { hwnd: value }
    }
}

impl From<HWND> for Window {
    fn from(value: HWND) -> Self {
        Self {
            hwnd: value.0 as isize,
        }
    }
}

#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct WindowDetails {
    pub title: String,
    pub exe: String,
    pub class: String,
}

impl TryFrom<Window> for WindowDetails {
    type Error = eyre::ErrReport;

    fn try_from(value: Window) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            title: value.title()?,
            exe: value.exe()?,
            class: value.class()?,
        })
    }
}

impl Display for Window {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut display = format!("(hwnd: {}", self.hwnd);

        if let Ok(title) = self.title() {
            write!(display, ", title: {title}")?;
        }

        if let Ok(exe) = self.exe() {
            write!(display, ", exe: {exe}")?;
        }

        if let Ok(class) = self.class() {
            write!(display, ", class: {class}")?;
        }

        write!(display, ")")?;

        write!(f, "{display}")
    }
}

impl Serialize for Window {
    fn serialize<S>(&self, serializer: S) -> eyre::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("Window", 5)?;
        state.serialize_field("hwnd", &self.hwnd)?;
        state.serialize_field(
            "title",
            &self
                .title()
                .unwrap_or_else(|_| String::from("could not get window title")),
        )?;
        state.serialize_field(
            "exe",
            &self
                .exe()
                .unwrap_or_else(|_| String::from("could not get window exe")),
        )?;
        state.serialize_field(
            "class",
            &self
                .class()
                .unwrap_or_else(|_| String::from("could not get window class")),
        )?;
        state.serialize_field(
            "rect",
            &WindowsApi::window_rect(self.hwnd).unwrap_or_default(),
        )?;
        state.end()
    }
}

struct TransparencyRenderDispatcher {
    hwnd: isize,
    start_opacity: u8,
    target_opacity: u8,
    style: AnimationStyle,
    is_opaque: bool,
}

impl TransparencyRenderDispatcher {
    const PREFIX: AnimationPrefix = AnimationPrefix::Transparency;

    pub fn new(
        hwnd: isize,
        is_opaque: bool,
        start_opacity: u8,
        target_opacity: u8,
        style: AnimationStyle,
    ) -> Self {
        Self {
            hwnd,
            start_opacity,
            target_opacity,
            style,
            is_opaque,
        }
    }
}

impl RenderDispatcher for TransparencyRenderDispatcher {
    fn get_animation_key(&self) -> String {
        new_animation_key(TransparencyRenderDispatcher::PREFIX, self.hwnd.to_string())
    }

    fn pre_render(&self) -> eyre::Result<()> {
        //transparent
        if !self.is_opaque {
            let window = Window::from(self.hwnd);
            let mut ex_style = window.ex_style()?;
            ex_style.insert(ExtendedWindowStyle::LAYERED);
            window.update_ex_style(&ex_style)?;
        }

        Ok(())
    }

    fn render(&self, progress: f64) -> eyre::Result<()> {
        WindowsApi::set_transparent(
            self.hwnd,
            self.start_opacity
                .lerp(self.target_opacity, progress, self.style),
        )
    }

    fn post_render(&self) -> eyre::Result<()> {
        //opaque
        if self.is_opaque {
            let window = Window::from(self.hwnd);
            let mut ex_style = window.ex_style()?;
            ex_style.remove(ExtendedWindowStyle::LAYERED);
            window.update_ex_style(&ex_style)?;
        }

        Ok(())
    }
}

#[derive(Copy, Clone, Debug, Display, EnumString, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
/// Aspect ratio for temporarily floating windows
pub enum AspectRatio {
    /// Predefined aspect ratio
    #[cfg_attr(feature = "schemars", schemars(title = "Predefined"))]
    Predefined(PredefinedAspectRatio),
    /// Custom W:H aspect ratio
    #[cfg_attr(feature = "schemars", schemars(title = "Custom"))]
    Custom(i32, i32),
}

impl Default for AspectRatio {
    fn default() -> Self {
        AspectRatio::Predefined(PredefinedAspectRatio::default())
    }
}

#[derive(Copy, Clone, Debug, Default, Display, EnumString, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
/// Predefined aspect ratio
pub enum PredefinedAspectRatio {
    /// 21:9
    Ultrawide,
    /// 16:9
    Widescreen,
    /// 4:3
    #[default]
    Standard,
}

impl AspectRatio {
    pub fn width_and_height(self) -> (i32, i32) {
        match self {
            AspectRatio::Predefined(predefined) => match predefined {
                PredefinedAspectRatio::Ultrawide => (21, 9),
                PredefinedAspectRatio::Widescreen => (16, 9),
                PredefinedAspectRatio::Standard => (4, 3),
            },
            AspectRatio::Custom(w, h) => (w, h),
        }
    }
}

impl Window {
    pub const fn hwnd(self) -> HWND {
        HWND(windows_api::as_ptr!(self.hwnd))
    }

    pub fn move_to_area(&mut self, current_area: &Rect, target_area: &Rect) -> eyre::Result<()> {
        let current_rect = WindowsApi::window_rect(self.hwnd)?;
        let x_diff = target_area.left - current_area.left;
        let y_diff = target_area.top - current_area.top;
        let x_ratio = f32::abs((target_area.right as f32) / (current_area.right as f32));
        let y_ratio = f32::abs((target_area.bottom as f32) / (current_area.bottom as f32));
        let window_relative_x = current_rect.left - current_area.left;
        let window_relative_y = current_rect.top - current_area.top;
        let corrected_relative_x = (window_relative_x as f32 * x_ratio) as i32;
        let corrected_relative_y = (window_relative_y as f32 * y_ratio) as i32;
        let window_x = current_area.left + corrected_relative_x;
        let window_y = current_area.top + corrected_relative_y;
        let left = x_diff + window_x;
        let top = y_diff + window_y;

        let corrected_width = (current_rect.right as f32 * x_ratio) as i32;
        let corrected_height = (current_rect.bottom as f32 * y_ratio) as i32;

        let new_rect = Rect {
            left,
            top,
            right: corrected_width,
            bottom: corrected_height,
        };

        let is_maximized = &new_rect == target_area;
        if is_maximized {
            windows_api::WindowsApi::unmaximize_window(self.hwnd);
            let animation_enabled = ANIMATION_ENABLED_PER_ANIMATION.lock();
            let move_enabled = animation_enabled
                .get(&GhostDispatcher::PREFIX)
                .is_some_and(|v| *v);
            drop(animation_enabled);

            if move_enabled || ANIMATION_ENABLED_GLOBAL.load(Ordering::SeqCst) {
                let anim_count = ANIMATION_MANAGER
                    .lock()
                    .count_in_progress(GhostDispatcher::PREFIX);
                self.set_position(&new_rect, true)?;
                let hwnd = self.hwnd;
                // Wait for the animation to finish before maximizing the window again, otherwise
                // we would be maximizing the window on the current monitor anyway
                thread::spawn(move || {
                    let mut new_anim_count = ANIMATION_MANAGER
                        .lock()
                        .count_in_progress(GhostDispatcher::PREFIX);
                    let mut max_wait = 2000; // Max waiting time. No one will be using an animation longer than 2s, right? RIGHT??? WHY?
                    while new_anim_count > anim_count && max_wait > 0 {
                        thread::sleep(Duration::from_millis(10));
                        new_anim_count = ANIMATION_MANAGER
                            .lock()
                            .count_in_progress(GhostDispatcher::PREFIX);
                        max_wait -= 1;
                    }
                    windows_api::WindowsApi::maximize_window(hwnd);
                });
            } else {
                self.set_position(&new_rect, true)?;
                windows_api::WindowsApi::maximize_window(self.hwnd);
            }
        } else {
            self.set_position(&new_rect, true)?;
        }

        Ok(())
    }

    pub fn center(&mut self, work_area: &Rect, resize: bool) -> eyre::Result<()> {
        let (target_width, target_height) = if resize {
            let (aspect_ratio_width, aspect_ratio_height) = FLOATING_WINDOW_TOGGLE_ASPECT_RATIO
                .lock()
                .width_and_height();
            let target_height = work_area.bottom / 2;
            let target_width = (target_height * aspect_ratio_width) / aspect_ratio_height;
            (target_width, target_height)
        } else {
            let current_rect = WindowsApi::window_rect(self.hwnd)?;
            (current_rect.right, current_rect.bottom)
        };

        let x = work_area.left + ((work_area.right - target_width) / 2);
        let y = work_area.top + ((work_area.bottom - target_height) / 2);

        self.set_position(
            &Rect {
                left: x,
                top: y,
                right: target_width,
                bottom: target_height,
            },
            true,
        )
    }

    pub fn set_position(&self, layout: &Rect, top: bool) -> eyre::Result<()> {
        // a window of the workspace that has been switched to slides in from the
        // side of the monitor, which is so even if it is where the layout puts it
        // already, as it was when it was hidden
        if let Some(slid) = transition::slide_in(*self, layout, top) {
            return slid;
        }

        // and it is put where it goes by that animation, which a layout that is
        // done while it is on its way is not to cancel
        if transition::is_sliding_in(self.hwnd) {
            return Ok(());
        }

        // a window that the user has hold of by an edge is where they put it, until
        // they let go
        if live_resize::is_dragging(self.hwnd) {
            return Ok(());
        }

        let window_rect = WindowsApi::window_rect(self.hwnd)?;

        if window_rect.eq(layout) {
            if live_resize::is_stepping() {
                tracing::debug!(
                    "live resize: hwnd {} is where it is to be, {layout:?}",
                    self.hwnd
                );
                live_resize::follow(self.hwnd, &window_rect, layout);
            }

            return Ok(());
        }

        // the neighbours of a window being dragged follow it as it goes, which is
        // not to be seen catching up
        if live_resize::is_stepping() {
            // what a window that is resized is seen to do is covered: the cover is where the
            // window is to be, which is the pointer's, and the window is sent there when
            // the drag is over
            if live_resize::follow(self.hwnd, &window_rect, layout) {
                return Ok(());
            }

            if live_resize::is_catching_up(self.hwnd, layout) {
                tracing::debug!(
                    "live resize: hwnd {} is at {window_rect:?}, not yet where it was sent, left alone for {layout:?}",
                    self.hwnd
                );
                return Ok(());
            }

            tracing::debug!(
                "live resize: hwnd {} sent to {layout:?} from {window_rect:?} ({})",
                self.hwnd,
                if live_resize::is_pacing() {
                    "step"
                } else {
                    "end"
                }
            );
            live_resize::sent(self.hwnd, layout);
            return WindowsApi::position_window_with_rect(
                self.hwnd,
                layout,
                &window_rect,
                top,
                true,
            );
        }

        // a command that resizes windows puts them where they go at once: one that is on its
        // way somewhere is stopped where it is, first
        if live_resize::is_in_place() {
            let key = new_animation_key(GhostDispatcher::PREFIX, self.hwnd.to_string());
            if ANIMATION_MANAGER.lock().in_progress(&key) {
                AnimationEngine::cancel(&key);
            }

            return WindowsApi::position_window_with_rect(
                self.hwnd,
                layout,
                &window_rect,
                top,
                true,
            );
        }

        let animation_enabled = ANIMATION_ENABLED_PER_ANIMATION.lock();
        let move_enabled = animation_enabled.get(&GhostDispatcher::PREFIX);

        if move_enabled.is_some_and(|enabled| *enabled)
            || ANIMATION_ENABLED_GLOBAL.load(Ordering::SeqCst)
        {
            let duration = Duration::from_millis(
                *ANIMATION_DURATION_PER_ANIMATION
                    .lock()
                    .get(&GhostDispatcher::PREFIX)
                    .unwrap_or(&ANIMATION_DURATION_GLOBAL.load(Ordering::SeqCst)),
            );
            let style = *ANIMATION_STYLE_PER_ANIMATION
                .lock()
                .get(&GhostDispatcher::PREFIX)
                .unwrap_or(&ANIMATION_STYLE_GLOBAL.lock());

            let render_dispatcher =
                GhostDispatcher::new(self.hwnd, window_rect, *layout, top, style);

            AnimationEngine::animate(render_dispatcher, duration)
        } else {
            WindowsApi::position_window_with_rect(self.hwnd, layout, &window_rect, top, true)
        }
    }

    pub fn is_maximized(self) -> bool {
        WindowsApi::is_zoomed(self.hwnd)
    }

    pub fn is_miminized(self) -> bool {
        WindowsApi::is_iconic(self.hwnd)
    }

    pub fn is_visible(self) -> bool {
        WindowsApi::is_window_visible(self.hwnd)
    }

    pub fn hide_with_border(self, hide_border: bool) {
        // a workspace that is sliding out hides its windows itself, when their
        // ghosts are up
        if transition::is_exiting(self.hwnd) {
            return;
        }

        let mut programmatically_hidden_hwnds = HIDDEN_HWNDS.lock();
        let already_hidden = programmatically_hidden_hwnds.contains(&self.hwnd);
        let hiding_behaviour = HIDING_BEHAVIOUR.lock();

        if already_hidden && matches!(*hiding_behaviour, HidingBehaviour::Cloak) {
            return;
        }

        if !already_hidden {
            programmatically_hidden_hwnds.push(self.hwnd);
        }

        #[allow(deprecated)]
        match *hiding_behaviour {
            HidingBehaviour::Hide => {
                WindowsApi::hide_window(self.hwnd);
                if !already_hidden {
                    cloaked::record(&programmatically_hidden_hwnds);
                }
            }
            HidingBehaviour::Minimize => WindowsApi::minimize_window(self.hwnd),
            HidingBehaviour::Cloak => {
                SetCloak(self.hwnd(), 1, 2);
                cloaked::record(&programmatically_hidden_hwnds);
            }
        }
        if hide_border {
            border_manager::hide_border(self.hwnd);
        }
    }

    pub fn hide(self) {
        self.hide_with_border(true);
    }

    pub fn restore_with_border(self, restore_border: bool) {
        // a workspace that is sliding in shows its windows itself, when they have
        // got there
        if transition::is_entering(self.hwnd) {
            return;
        }

        let mut programmatically_hidden_hwnds = HIDDEN_HWNDS.lock();
        let was_hidden = if let Some(idx) = programmatically_hidden_hwnds
            .iter()
            .position(|&hwnd| hwnd == self.hwnd)
        {
            programmatically_hidden_hwnds.remove(idx);
            true
        } else {
            false
        };

        let hiding_behaviour = HIDING_BEHAVIOUR.lock();

        #[allow(deprecated)]
        match *hiding_behaviour {
            HidingBehaviour::Hide => {
                WindowsApi::restore_window(self.hwnd);
                if was_hidden {
                    cloaked::record(&programmatically_hidden_hwnds);
                }
            }
            HidingBehaviour::Minimize => {
                WindowsApi::restore_window(self.hwnd);
            }
            HidingBehaviour::Cloak => {
                SetCloak(self.hwnd(), 1, 0);
                if was_hidden {
                    cloaked::record(&programmatically_hidden_hwnds);
                }
            }
        }
        if restore_border {
            border_manager::show_border(self.hwnd);
        }
    }

    pub fn restore(self) {
        self.restore_with_border(true);
    }

    pub fn minimize(self) {
        let exe = self.exe().unwrap_or_default();
        if !exe.contains("komorebi-bar") {
            WindowsApi::minimize_window(self.hwnd);
        }
    }

    pub fn close(self) -> eyre::Result<()> {
        WindowsApi::close_window(self.hwnd)
    }

    pub fn switch_hiding_behaviour(new_behaviour: HidingBehaviour) {
        let programmatically_hidden_hwnds = HIDDEN_HWNDS.lock();
        let mut hiding_behaviour = HIDING_BEHAVIOUR.lock();
        let old_behaviour = *hiding_behaviour;

        migrate_hiding_behaviour_with(
            old_behaviour,
            new_behaviour,
            &programmatically_hidden_hwnds,
            |op| match op {
                HidingMigrationOp::Uncloak(hwnd) => SetCloak(Window::from(hwnd).hwnd(), 1, 0),
                HidingMigrationOp::Cloak(hwnd) => SetCloak(Window::from(hwnd).hwnd(), 1, 2),
                HidingMigrationOp::Restore(hwnd) => WindowsApi::restore_window(hwnd),
                HidingMigrationOp::Hide(hwnd) => WindowsApi::hide_window(hwnd),
                HidingMigrationOp::Minimize(hwnd) => WindowsApi::minimize_window(hwnd),
                HidingMigrationOp::RecordCloaked(hwnds) => cloaked::record(hwnds),
            },
        );

        *hiding_behaviour = new_behaviour;
    }

    pub fn maximize(self) {
        let mut programmatically_hidden_hwnds = HIDDEN_HWNDS.lock();
        if let Some(idx) = programmatically_hidden_hwnds
            .iter()
            .position(|&hwnd| hwnd == self.hwnd)
        {
            programmatically_hidden_hwnds.remove(idx);
            let hiding_behaviour = HIDING_BEHAVIOUR.lock();
            if matches!(*hiding_behaviour, HidingBehaviour::Cloak) {
                SetCloak(self.hwnd(), 1, 0);
                cloaked::record(&programmatically_hidden_hwnds);
            }
        }

        WindowsApi::maximize_window(self.hwnd);
    }

    pub fn unmaximize(self) {
        let mut programmatically_hidden_hwnds = HIDDEN_HWNDS.lock();
        if let Some(idx) = programmatically_hidden_hwnds
            .iter()
            .position(|&hwnd| hwnd == self.hwnd)
        {
            programmatically_hidden_hwnds.remove(idx);
            let hiding_behaviour = HIDING_BEHAVIOUR.lock();
            if matches!(*hiding_behaviour, HidingBehaviour::Cloak) {
                SetCloak(self.hwnd(), 1, 0);
                cloaked::record(&programmatically_hidden_hwnds);
            }
        }

        WindowsApi::unmaximize_window(self.hwnd);
    }

    pub fn focus(self, mouse_follows_focus: bool) -> eyre::Result<()> {
        // Focusing a window that is hidden shows it, which is not for it to be
        // when it is yet to slide in: it is focused when its animation shows it
        if transition::is_entering(self.hwnd) {
            transition::focus_when_shown(self.hwnd, mouse_follows_focus);
            return Ok(());
        }

        // If the target window is already focused, do nothing.
        if let Ok(ihwnd) = WindowsApi::foreground_window()
            && ihwnd == self.hwnd
        {
            // Center cursor in Window
            if mouse_follows_focus {
                WindowsApi::center_cursor_in_rect(&WindowsApi::window_rect(self.hwnd)?)?;
            }

            return Ok(());
        }

        WindowsApi::raise_and_focus_window(self.hwnd)?;

        // Center cursor in Window
        if mouse_follows_focus {
            WindowsApi::center_cursor_in_rect(&WindowsApi::window_rect(self.hwnd)?)?;
        }

        Ok(())
    }

    pub fn is_focused(self) -> bool {
        WindowsApi::foreground_window().unwrap_or_default() == self.hwnd
    }

    pub fn transparent(self) -> eyre::Result<()> {
        let animation_enabled = ANIMATION_ENABLED_PER_ANIMATION.lock();
        let transparent_enabled = animation_enabled.get(&TransparencyRenderDispatcher::PREFIX);

        if transparent_enabled.is_some_and(|enabled| *enabled)
            || ANIMATION_ENABLED_GLOBAL.load(Ordering::SeqCst)
        {
            let duration = Duration::from_millis(
                *ANIMATION_DURATION_PER_ANIMATION
                    .lock()
                    .get(&TransparencyRenderDispatcher::PREFIX)
                    .unwrap_or(&ANIMATION_DURATION_GLOBAL.load(Ordering::SeqCst)),
            );
            let style = *ANIMATION_STYLE_PER_ANIMATION
                .lock()
                .get(&TransparencyRenderDispatcher::PREFIX)
                .unwrap_or(&ANIMATION_STYLE_GLOBAL.lock());

            let render_dispatcher = TransparencyRenderDispatcher::new(
                self.hwnd,
                false,
                WindowsApi::get_transparent(self.hwnd).unwrap_or(255),
                transparency_manager::TRANSPARENCY_ALPHA.load_consume(),
                style,
            );

            AnimationEngine::animate(render_dispatcher, duration)
        } else {
            let mut ex_style = self.ex_style()?;
            ex_style.insert(ExtendedWindowStyle::LAYERED);
            self.update_ex_style(&ex_style)?;
            WindowsApi::set_transparent(
                self.hwnd,
                transparency_manager::TRANSPARENCY_ALPHA.load_consume(),
            )
        }
    }

    pub fn opaque(self) -> eyre::Result<()> {
        let animation_enabled = ANIMATION_ENABLED_PER_ANIMATION.lock();
        let transparent_enabled = animation_enabled.get(&TransparencyRenderDispatcher::PREFIX);

        if transparent_enabled.is_some_and(|enabled| *enabled)
            || ANIMATION_ENABLED_GLOBAL.load(Ordering::SeqCst)
        {
            let duration = Duration::from_millis(
                *ANIMATION_DURATION_PER_ANIMATION
                    .lock()
                    .get(&TransparencyRenderDispatcher::PREFIX)
                    .unwrap_or(&ANIMATION_DURATION_GLOBAL.load(Ordering::SeqCst)),
            );
            let style = *ANIMATION_STYLE_PER_ANIMATION
                .lock()
                .get(&TransparencyRenderDispatcher::PREFIX)
                .unwrap_or(&ANIMATION_STYLE_GLOBAL.lock());

            let render_dispatcher = TransparencyRenderDispatcher::new(
                self.hwnd,
                true,
                WindowsApi::get_transparent(self.hwnd)
                    .unwrap_or(transparency_manager::TRANSPARENCY_ALPHA.load_consume()),
                255,
                style,
            );

            AnimationEngine::animate(render_dispatcher, duration)
        } else {
            let mut ex_style = self.ex_style()?;
            ex_style.remove(ExtendedWindowStyle::LAYERED);
            self.update_ex_style(&ex_style)
        }
    }

    pub fn set_accent(self, colour: u32) -> eyre::Result<()> {
        WindowsApi::set_window_accent(self.hwnd, Some(colour))
    }

    pub fn remove_accent(self) -> eyre::Result<()> {
        WindowsApi::set_window_accent(self.hwnd, None)
    }

    #[cfg(target_pointer_width = "64")]
    pub fn update_style(self, style: &WindowStyle) -> eyre::Result<()> {
        WindowsApi::update_style(self.hwnd, isize::try_from(style.bits())?)
    }

    #[cfg(target_pointer_width = "32")]
    pub fn update_style(self, style: &WindowStyle) -> eyre::Result<()> {
        WindowsApi::update_style(self.hwnd, i32::try_from(style.bits())?)
    }

    #[cfg(target_pointer_width = "64")]
    pub fn update_ex_style(self, style: &ExtendedWindowStyle) -> eyre::Result<()> {
        WindowsApi::update_ex_style(self.hwnd, isize::try_from(style.bits())?)
    }

    #[cfg(target_pointer_width = "32")]
    pub fn update_ex_style(self, style: &ExtendedWindowStyle) -> eyre::Result<()> {
        WindowsApi::update_ex_style(self.hwnd, i32::try_from(style.bits())?)
    }

    pub fn style(self) -> eyre::Result<WindowStyle> {
        let bits = u32::try_from(WindowsApi::gwl_style(self.hwnd)?)?;
        Ok(WindowStyle::from_bits_truncate(bits))
    }

    pub fn ex_style(self) -> eyre::Result<ExtendedWindowStyle> {
        let bits = u32::try_from(WindowsApi::gwl_ex_style(self.hwnd)?)?;
        Ok(ExtendedWindowStyle::from_bits_truncate(bits))
    }

    pub fn title(self) -> eyre::Result<String> {
        WindowsApi::window_text_w(self.hwnd)
    }

    pub fn exe_and_path(self) -> eyre::Result<(String, String)> {
        let (process_id, _) = WindowsApi::window_thread_process_id(self.hwnd);
        if process_id != 0 {
            let cache = WINDOW_META_CACHE.lock();
            if let Some(meta) = cache.get(&(self.hwnd, process_id))
                && let (Some(exe), Some(path)) = (&meta.exe, &meta.path)
            {
                return Ok((exe.clone(), path.clone()));
            }
        }

        let handle = WindowsApi::process_handle(process_id)?;
        let path_res = WindowsApi::exe_path(handle);
        WindowsApi::close_process(handle)?;
        let path = path_res?;
        let exe = path
            .split('\\')
            .next_back()
            .ok_or_eyre("there is no last element")?
            .to_string();

        if process_id != 0 {
            let mut cache = WINDOW_META_CACHE.lock();
            if cache.len() >= 1024 {
                cache.clear();
            }
            let entry = cache.entry((self.hwnd, process_id)).or_default();
            entry.exe = Some(exe.clone());
            entry.path = Some(path.clone());
        }

        Ok((exe, path))
    }

    pub fn path(self) -> eyre::Result<String> {
        self.exe_and_path().map(|(_, path)| path)
    }

    pub fn exe(self) -> eyre::Result<String> {
        self.exe_and_path().map(|(exe, _)| exe)
    }

    pub fn process_id(self) -> u32 {
        let (process_id, _) = WindowsApi::window_thread_process_id(self.hwnd);
        process_id
    }

    pub fn class(self) -> eyre::Result<String> {
        let (process_id, _) = WindowsApi::window_thread_process_id(self.hwnd);
        if process_id != 0 {
            let cache = WINDOW_META_CACHE.lock();
            if let Some(meta) = cache.get(&(self.hwnd, process_id))
                && let Some(class) = &meta.class
            {
                return Ok(class.clone());
            }
        }

        let class = WindowsApi::real_window_class_w(self.hwnd)?;
        if process_id != 0 {
            let mut cache = WINDOW_META_CACHE.lock();
            if cache.len() >= 1024 {
                cache.clear();
            }
            let entry = cache.entry((self.hwnd, process_id)).or_default();
            entry.class = Some(class.clone());
        }
        Ok(class)
    }

    pub fn is_cloaked(self) -> eyre::Result<bool> {
        WindowsApi::is_window_cloaked(self.hwnd)
    }

    pub fn is_window(self) -> bool {
        WindowsApi::is_window(self.hwnd)
    }

    pub fn remove_title_bar(self) -> eyre::Result<()> {
        let mut style = self.style()?;
        style.remove(WindowStyle::CAPTION);
        style.remove(WindowStyle::THICKFRAME);
        self.update_style(&style)
    }

    pub fn add_title_bar(self) -> eyre::Result<()> {
        let mut style = self.style()?;
        style.insert(WindowStyle::CAPTION);
        style.insert(WindowStyle::THICKFRAME);
        self.update_style(&style)
    }

    /// Raise the window to the top of the Z order, but do not activate or focus
    /// it. Use raise_and_focus_window to activate and focus a window.
    /// It also checks if there is a border attached to this window and if it is
    /// it raises it as well.
    pub fn raise(self) -> eyre::Result<()> {
        WindowsApi::raise_window(self.hwnd)?;
        if let Some(border_info) = crate::border_manager::window_border(self.hwnd) {
            WindowsApi::raise_window(border_info.border_hwnd)?;
        }
        Ok(())
    }

    /// Lower the window to the bottom of the Z order, but do not activate or focus
    /// it.
    /// It also checks if there is a border attached to this window and if it is
    /// it lowers it as well.
    pub fn lower(self) -> eyre::Result<()> {
        WindowsApi::lower_window(self.hwnd)?;
        if let Some(border_info) = crate::border_manager::window_border(self.hwnd) {
            WindowsApi::lower_window(border_info.border_hwnd)?;
        }
        Ok(())
    }

    #[tracing::instrument(fields(exe, title), skip(debug))]
    pub fn should_manage(
        self,
        event: Option<WindowManagerEvent>,
        debug: &mut RuleDebug,
    ) -> eyre::Result<bool> {
        let mut matched_ignore = false;
        self.should_manage_inner(event, Some(debug), &mut matched_ignore)
    }

    /// Hot-path variant for `process_event` that avoids populating `RuleDebug` string clones
    /// and skips dead `FLOATING_APPLICATIONS` scans.
    pub fn should_manage_for_event(
        self,
        event: WindowManagerEvent,
        matched_ignore: &mut bool,
    ) -> eyre::Result<bool> {
        self.should_manage_inner(Some(event), None, matched_ignore)
    }

    fn should_manage_inner(
        self,
        event: Option<WindowManagerEvent>,
        mut debug: Option<&mut RuleDebug>,
        matched_ignore: &mut bool,
    ) -> eyre::Result<bool> {
        if !self.is_window() {
            return Ok(false);
        }

        if let Some(d) = debug.as_deref_mut() {
            d.is_window = true;
        }

        let min_width = MINIMUM_WIDTH.load(Ordering::Relaxed);
        let min_height = MINIMUM_HEIGHT.load(Ordering::Relaxed);
        if min_width > 0 || min_height > 0 {
            let rect = WindowsApi::window_rect(self.hwnd).unwrap_or_default();

            if rect.right < min_width {
                return Ok(false);
            }

            if let Some(d) = debug.as_deref_mut() {
                d.has_minimum_width = true;
            }

            if rect.bottom < min_height {
                return Ok(false);
            }

            if let Some(d) = debug.as_deref_mut() {
                d.has_minimum_height = true;
            }
        } else if let Some(d) = debug.as_deref_mut() {
            d.has_minimum_width = true;
            d.has_minimum_height = true;
        }

        let Ok(title) = self.title() else {
            return Ok(false);
        };

        if let Some(d) = debug.as_deref_mut() {
            d.has_title = true;
        }

        let allow_cloaked = event.is_some_and(|e| {
            matches!(
                e,
                WindowManagerEvent::Hide(_, _) | WindowManagerEvent::Cloak(_, _)
            )
        });

        // Skip the DWM cloak IPC when `allow_cloaked` makes its value irrelevant (unless debug).
        let is_cloaked = if allow_cloaked && debug.is_none() {
            false
        } else {
            self.is_cloaked().unwrap_or_default()
        };

        if let Some(d) = debug.as_deref_mut() {
            d.is_cloaked = is_cloaked;
            d.allow_cloaked = allow_cloaked;
        }

        match (allow_cloaked, is_cloaked) {
            // If allowing cloaked windows, we don't need to check the cloaked status
            (true, _) |
            // If not allowing cloaked windows, we need to ensure the window is not cloaked
            (false, false) => {
                if let (Ok((exe_name, path)), Ok(class)) = (self.exe_and_path(), self.class()) {
                    if let Some(d) = debug.as_deref_mut() {
                        d.title = Some(title.clone());
                        d.exe_name = Some(exe_name.clone());
                        d.class = Some(class.clone());
                        d.path = Some(path.clone());
                    }
                    // calls for styles can fail quite often for events with windows that aren't really "windows"
                    // since we have moved up calls of should_manage to the beginning of the process_event handler,
                    // we should handle failures here gracefully to be able to continue the execution of process_event
                    if let (Ok(style), Ok(ex_style)) = (&self.style(), &self.ex_style()) {
                        if let Some(d) = debug.as_deref_mut() {
                            d.window_style = Some(*style);
                            d.extended_window_style = Some(*ex_style);
                        }
                        let eligible = window_is_eligible_inner(
                            self.hwnd,
                            &title,
                            &exe_name,
                            &class,
                            &path,
                            style,
                            ex_style,
                            event,
                            debug.as_deref_mut(),
                            matched_ignore,
                        );
                        if let Some(d) = debug {
                            d.should_manage = eligible;
                        }
                        return Ok(eligible);
                    }
                }
            }
            _ => {}
        }

        Ok(false)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RuleDebug {
    pub should_manage: bool,
    pub is_window: bool,
    pub has_minimum_width: bool,
    pub has_minimum_height: bool,
    pub has_title: bool,
    pub is_cloaked: bool,
    pub allow_cloaked: bool,
    pub allow_layered_transparency: bool,
    pub window_style: Option<WindowStyle>,
    pub extended_window_style: Option<ExtendedWindowStyle>,
    pub title: Option<String>,
    pub exe_name: Option<String>,
    pub class: Option<String>,
    pub path: Option<String>,
    pub matches_permaignore_class: Option<String>,
    pub matches_ignore_identifier: Option<MatchingRule>,
    pub matches_managed_override: Option<MatchingRule>,
    pub matches_layered_whitelist: Option<MatchingRule>,
    pub matches_floating_applications: Option<MatchingRule>,
    pub matches_wsl2_gui: Option<String>,
    pub matches_no_titlebar: Option<MatchingRule>,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn window_is_eligible_inner(
    hwnd: isize,
    title: &String,
    exe_name: &String,
    class: &String,
    path: &str,
    style: &WindowStyle,
    ex_style: &ExtendedWindowStyle,
    event: Option<WindowManagerEvent>,
    mut debug: Option<&mut RuleDebug>,
    matched_ignore: &mut bool,
) -> bool {
    {
        let permaignore_classes = PERMAIGNORE_CLASSES.lock();
        if permaignore_classes.contains(class) {
            if let Some(d) = debug.as_deref_mut() {
                d.matches_permaignore_class = Some(class.clone());
            }
            return false;
        }
    }

    let regex_identifiers = REGEX_IDENTIFIERS.lock();

    let ignore_identifiers = IGNORE_IDENTIFIERS.lock();
    let should_ignore = if let Some(d) = debug.as_deref_mut() {
        if let Some(rule) = should_act(
            title,
            exe_name,
            class,
            path,
            &ignore_identifiers,
            &regex_identifiers,
        ) {
            d.matches_ignore_identifier = Some(rule);
            *matched_ignore = true;
            true
        } else {
            false
        }
    } else if should_act_matches(
        title,
        exe_name,
        class,
        path,
        &ignore_identifiers,
        &regex_identifiers,
    ) {
        *matched_ignore = true;
        true
    } else {
        false
    };

    let mut managed_override: Option<bool> = None;
    let check_managed_override =
        |debug: &mut Option<&mut RuleDebug>, regex_identifiers: &HashMap<String, Regex>| -> bool {
            let manage_identifiers = MANAGE_IDENTIFIERS.lock();
            if let Some(d) = debug.as_deref_mut() {
                if let Some(rule) = should_act(
                    title,
                    exe_name,
                    class,
                    path,
                    &manage_identifiers,
                    regex_identifiers,
                ) {
                    d.matches_managed_override = Some(rule);
                    true
                } else {
                    false
                }
            } else {
                should_act_matches(
                    title,
                    exe_name,
                    class,
                    path,
                    &manage_identifiers,
                    regex_identifiers,
                )
            }
        };

    if debug.is_some() || should_ignore {
        managed_override = Some(check_managed_override(&mut debug, &regex_identifiers));
    }

    if let Some(d) = debug.as_deref_mut() {
        let floating_identifiers = FLOATING_APPLICATIONS.lock();
        if let Some(rule) = should_act(
            title,
            exe_name,
            class,
            path,
            &floating_identifiers,
            &regex_identifiers,
        ) {
            d.matches_floating_applications = Some(rule);
        }
    }

    if should_ignore && !managed_override.unwrap_or(false) {
        return false;
    }

    let is_layered = ex_style.contains(ExtendedWindowStyle::LAYERED);
    let allow_layered = if is_layered || debug.is_some() {
        let layered_whitelist = LAYERED_WHITELIST.lock();
        let mut allow = if let Some(d) = debug.as_deref_mut() {
            if let Some(rule) = should_act(
                title,
                exe_name,
                class,
                path,
                &layered_whitelist,
                &regex_identifiers,
            ) {
                d.matches_layered_whitelist = Some(rule);
                true
            } else {
                false
            }
        } else {
            should_act_matches(
                title,
                exe_name,
                class,
                path,
                &layered_whitelist,
                &regex_identifiers,
            )
        };

        if !allow
            && (transparency_manager::contains_known_hwnd(hwnd)
                // we always want to process hide events for windows with transparency, even on other
                // monitors, because we don't want to be left with ghost tiles
                || matches!(event, Some(WindowManagerEvent::Hide(_, _))))
        {
            if let Some(d) = debug.as_deref_mut() {
                d.allow_layered_transparency = true;
            }
            allow = true;
        }
        allow
    } else {
        false
    };

    let has_standard_frame =
        style.contains(WindowStyle::CAPTION) && ex_style.contains(ExtendedWindowStyle::WINDOWEDGE);

    let allow_wsl2_gui = if !has_standard_frame || debug.is_some() {
        let wsl2_ui_processes = WSL2_UI_PROCESSES.lock();
        let allow = wsl2_ui_processes.contains(exe_name);
        if allow && let Some(d) = debug.as_deref_mut() {
            d.matches_wsl2_gui = Some(exe_name.clone());
        }
        allow
    } else {
        false
    };

    let allow_titlebar_removed = if !has_standard_frame || debug.is_some() {
        let titlebars_removed = NO_TITLEBAR.lock();
        if let Some(d) = debug {
            if let Some(rule) = should_act(
                title,
                exe_name,
                class,
                path,
                &titlebars_removed,
                &regex_identifiers,
            ) {
                d.matches_no_titlebar = Some(rule);
                true
            } else {
                false
            }
        } else {
            should_act_matches(
                title,
                exe_name,
                class,
                path,
                &titlebars_removed,
                &regex_identifiers,
            )
        }
    } else {
        false
    };

    // Slow-application compensation is only needed once when a newly-launched window first
    // appears (Show / Uncloak / Manage / initial enumeration), never on FocusChange, TitleUpdate,
    // Hide, MouseCapture, or MoveResize events for an already-initialized HWND.
    let is_launch_discovery = matches!(
        event,
        None | Some(
            WindowManagerEvent::Show(_, _)
                | WindowManagerEvent::Uncloak(_, _)
                | WindowManagerEvent::Manage(_)
        )
    );

    let should_sleep = {
        if is_launch_discovery && !SLOW_APP_COMPENSATED.lock().contains(&hwnd) {
            let slow_application_identifiers = SLOW_APPLICATION_IDENTIFIERS.lock();
            if should_act_matches(
                title,
                exe_name,
                class,
                path,
                &slow_application_identifiers,
                &regex_identifiers,
            ) {
                let mut compensated = SLOW_APP_COMPENSATED.lock();
                if compensated.len() >= 1024 {
                    compensated.clear();
                }
                compensated.insert(hwnd);
                true
            } else {
                false
            }
        } else {
            false
        }
    };

    let standard_eligible = (allow_wsl2_gui || allow_titlebar_removed || has_standard_frame)
        && !ex_style.contains(ExtendedWindowStyle::DLGMODALFRAME)
        // Get a lot of dupe events coming through that make the redrawing go crazy
        // on FocusChange events if I don't filter out this one. But, if we are
        // allowing a specific layered window on the whitelist (like Steam), it should
        // pass this check
        && (allow_layered || !is_layered);

    let managed_override = managed_override.unwrap_or_else(|| {
        if standard_eligible {
            false
        } else {
            let manage_identifiers = MANAGE_IDENTIFIERS.lock();
            should_act_matches(
                title,
                exe_name,
                class,
                path,
                &manage_identifiers,
                &regex_identifiers,
            )
        }
    });

    drop(ignore_identifiers);
    drop(regex_identifiers);

    if should_sleep {
        std::thread::sleep(Duration::from_millis(
            SLOW_APPLICATION_COMPENSATION_TIME.load(Ordering::SeqCst),
        ));
    }

    if standard_eligible || managed_override {
        return true;
    } else if let Some(event) = event {
        tracing::debug!(
            "ignoring (exe: {}, title: {}, event: {})",
            exe_name,
            title,
            event
        );
    }

    false
}

/// Zero-clone hot-path matcher returning whether any rule in `identifiers` matches.
pub fn should_act_matches(
    title: &str,
    exe_name: &str,
    class: &str,
    path: &str,
    identifiers: &[MatchingRule],
    regex_identifiers: &HashMap<String, Regex>,
) -> bool {
    identifiers.iter().any(|rule| match rule {
        MatchingRule::Simple(identifier) => {
            should_act_individual(title, exe_name, class, path, identifier, regex_identifiers)
        }
        MatchingRule::Composite(identifiers) => identifiers.iter().all(|identifier| {
            should_act_individual(title, exe_name, class, path, identifier, regex_identifiers)
        }),
    })
}

#[allow(clippy::cognitive_complexity, clippy::too_many_lines)]
pub fn should_act(
    title: &str,
    exe_name: &str,
    class: &str,
    path: &str,
    identifiers: &[MatchingRule],
    regex_identifiers: &HashMap<String, Regex>,
) -> Option<MatchingRule> {
    for rule in identifiers.iter().rev() {
        let matched = match rule {
            MatchingRule::Simple(identifier) => {
                should_act_individual(title, exe_name, class, path, identifier, regex_identifiers)
            }
            MatchingRule::Composite(identifiers) => identifiers.iter().all(|identifier| {
                should_act_individual(title, exe_name, class, path, identifier, regex_identifiers)
            }),
        };

        if matched {
            return Some(rule.clone());
        }
    }

    None
}

pub fn should_act_individual(
    title: &str,
    exe_name: &str,
    class: &str,
    path: &str,
    identifier: &IdWithIdentifier,
    regex_identifiers: &HashMap<String, Regex>,
) -> bool {
    let mut should_act = false;

    match identifier.matching_strategy {
        None | Some(MatchingStrategy::Legacy) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if title.starts_with(&identifier.id) || title.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if class.starts_with(&identifier.id) || class.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if exe_name.eq(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if path.eq(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::Equals) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if title.eq(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if class.eq(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if exe_name.eq(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if path.eq(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::DoesNotEqual) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if !title.eq(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if !class.eq(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if !exe_name.eq(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if !path.eq(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::StartsWith) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if title.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if class.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if exe_name.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if path.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::DoesNotStartWith) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if !title.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if !class.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if !exe_name.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if !path.starts_with(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::EndsWith) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if title.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if class.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if exe_name.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if path.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::DoesNotEndWith) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if !title.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if !class.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if !exe_name.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if !path.ends_with(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::Contains) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if title.contains(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if class.contains(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if exe_name.contains(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if path.contains(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::DoesNotContain) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if !title.contains(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if !class.contains(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if !exe_name.contains(&identifier.id) {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if !path.contains(&identifier.id) {
                    should_act = true;
                }
            }
        },
        Some(MatchingStrategy::Regex) => match identifier.kind {
            ApplicationIdentifier::Title => {
                if let Some(re) = regex_identifiers.get(&identifier.id)
                    && re.is_match(title)
                {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Class => {
                if let Some(re) = regex_identifiers.get(&identifier.id)
                    && re.is_match(class)
                {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Exe => {
                if let Some(re) = regex_identifiers.get(&identifier.id)
                    && re.is_match(exe_name)
                {
                    should_act = true;
                }
            }
            ApplicationIdentifier::Path => {
                if let Some(re) = regex_identifiers.get(&identifier.id)
                    && re.is_match(path)
                {
                    should_act = true;
                }
            }
        },
    }

    should_act
}

#[derive(Debug, PartialEq, Eq)]
enum HidingMigrationOp<'a> {
    Uncloak(isize),
    Cloak(isize),
    Restore(isize),
    Hide(isize),
    Minimize(isize),
    RecordCloaked(&'a [isize]),
}

#[allow(deprecated)]
fn migrate_hiding_behaviour_with(
    old_behaviour: HidingBehaviour,
    new_behaviour: HidingBehaviour,
    hidden_hwnds: &[isize],
    mut apply: impl FnMut(HidingMigrationOp<'_>),
) {
    if old_behaviour == new_behaviour {
        return;
    }

    for &hwnd in hidden_hwnds {
        match old_behaviour {
            HidingBehaviour::Cloak => apply(HidingMigrationOp::Uncloak(hwnd)),
            HidingBehaviour::Hide | HidingBehaviour::Minimize => {
                apply(HidingMigrationOp::Restore(hwnd))
            }
        }

        match new_behaviour {
            HidingBehaviour::Cloak => apply(HidingMigrationOp::Cloak(hwnd)),
            HidingBehaviour::Hide => apply(HidingMigrationOp::Hide(hwnd)),
            HidingBehaviour::Minimize => apply(HidingMigrationOp::Minimize(hwnd)),
        }
    }

    if matches!(
        new_behaviour,
        HidingBehaviour::Cloak | HidingBehaviour::Hide
    ) {
        apply(HidingMigrationOp::RecordCloaked(hidden_hwnds));
    } else if matches!(
        old_behaviour,
        HidingBehaviour::Cloak | HidingBehaviour::Hide
    ) {
        apply(HidingMigrationOp::RecordCloaked(&[]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(deprecated)]
    fn test_ext03_migrate_hiding_behaviour_cloak_to_hide_and_back() {
        let mut ops: Vec<String> = Vec::new();
        let mut recorded: Vec<Vec<isize>> = Vec::new();

        migrate_hiding_behaviour_with(
            HidingBehaviour::Cloak,
            HidingBehaviour::Hide,
            &[10, 20],
            |op| match op {
                HidingMigrationOp::Uncloak(h) => ops.push(format!("uncloak:{h}")),
                HidingMigrationOp::Cloak(h) => ops.push(format!("cloak:{h}")),
                HidingMigrationOp::Restore(h) => ops.push(format!("restore:{h}")),
                HidingMigrationOp::Hide(h) => ops.push(format!("hide:{h}")),
                HidingMigrationOp::Minimize(h) => ops.push(format!("minimize:{h}")),
                HidingMigrationOp::RecordCloaked(list) => recorded.push(list.to_vec()),
            },
        );

        assert_eq!(ops, vec!["uncloak:10", "hide:10", "uncloak:20", "hide:20"]);
        assert_eq!(recorded, vec![vec![10, 20]]);

        ops.clear();
        recorded.clear();

        migrate_hiding_behaviour_with(
            HidingBehaviour::Hide,
            HidingBehaviour::Cloak,
            &[10, 20],
            |op| match op {
                HidingMigrationOp::Uncloak(h) => ops.push(format!("uncloak:{h}")),
                HidingMigrationOp::Cloak(h) => ops.push(format!("cloak:{h}")),
                HidingMigrationOp::Restore(h) => ops.push(format!("restore:{h}")),
                HidingMigrationOp::Hide(h) => ops.push(format!("hide:{h}")),
                HidingMigrationOp::Minimize(h) => ops.push(format!("minimize:{h}")),
                HidingMigrationOp::RecordCloaked(list) => recorded.push(list.to_vec()),
            },
        );

        assert_eq!(
            ops,
            vec!["restore:10", "cloak:10", "restore:20", "cloak:20"]
        );
        assert_eq!(recorded, vec![vec![10, 20]]);
    }

    #[test]
    fn test_should_act_preserves_last_match_and_evict_meta_cache() {
        let rules = vec![
            MatchingRule::Simple(IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: String::from("app.exe"),
                matching_strategy: Some(MatchingStrategy::Equals),
            }),
            MatchingRule::Composite(vec![
                IdWithIdentifier {
                    kind: ApplicationIdentifier::Exe,
                    id: String::from("app.exe"),
                    matching_strategy: Some(MatchingStrategy::Equals),
                },
                IdWithIdentifier {
                    kind: ApplicationIdentifier::Title,
                    id: String::from("Main"),
                    matching_strategy: Some(MatchingStrategy::Contains),
                },
            ]),
        ];
        let regexes = HashMap::new();
        let matched = should_act(
            "Main Window",
            "app.exe",
            "Cls",
            "C:\\app.exe",
            &rules,
            &regexes,
        );
        assert_eq!(matched, Some(rules[1].clone()));

        {
            let mut cache = WINDOW_META_CACHE.lock();
            cache.insert(
                (999_001, 42),
                WindowMeta {
                    exe: Some(String::from("app.exe")),
                    path: Some(String::from("C:\\app.exe")),
                    class: Some(String::from("Cls")),
                },
            );
        }
        evict_meta_cache(999_001);
        assert!(!WINDOW_META_CACHE.lock().contains_key(&(999_001, 42)));
    }

    #[test]
    fn slow_app_compensation_skips_focus_change_and_evicts_on_destroy() {
        use crate::winevent::WinEvent;
        use std::time::Instant;

        let hwnd = 0x7F00_0042isize;
        let style = WindowStyle::CAPTION | WindowStyle::VISIBLE;
        let ex_style = ExtendedWindowStyle::WINDOWEDGE;
        let title = String::from("Mozilla Firefox");
        let exe = String::from("firefox.exe");
        let cls = String::from("MozillaWindowClass");
        let path = r"C:\Program Files\Mozilla Firefox\firefox.exe";
        let ev = Some(WindowManagerEvent::FocusChange(
            WinEvent::SystemForeground,
            Window::from(hwnd),
        ));

        let mut matched_ignore = false;
        let t0 = Instant::now();
        let eligible = window_is_eligible_inner(
            hwnd,
            &title,
            &exe,
            &cls,
            path,
            &style,
            &ex_style,
            ev,
            None,
            &mut matched_ignore,
        );
        let elapsed = t0.elapsed();

        assert!(eligible);
        assert!(
            elapsed < Duration::from_millis(15),
            "FocusChange on slow app must not block for slow-app sleep, took {elapsed:?}"
        );
        assert!(!SLOW_APP_COMPENSATED.lock().contains(&hwnd));

        SLOW_APP_COMPENSATED.lock().insert(hwnd);
        evict_meta_cache(hwnd);
        assert!(!SLOW_APP_COMPENSATED.lock().contains(&hwnd));
    }
}
