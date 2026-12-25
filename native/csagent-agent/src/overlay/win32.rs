//! Win32 + Direct2D/DirectWrite implementation of the overlay window.
//!
//! Layout and component tokens are taken directly from WinUI 3 and Slint's
//! Fluent style source:
//! - `ControlCornerRadius = 4px` (`CornerRadius_themeresources.xaml`); outer
//!   window corners use DWM `DWMWCP_ROUND`.
//! - Control minimum height `32px` (Slint `button.slint` / `lineedit.slint`),
//!   `TextControlThemePadding` horizontal padding and `12px` input padding.
//! - List item height `40px` (`FluentSizeSettings.item-height`), transparent
//!   idle rows (no nested card rectangles), `3x16` accent selection bar.
//! - LineEdit focus underline geometry from `lineedit.slint`:
//!   `x = radius`, `width = width - 2*radius`, `height = 2px`, radius `1px`.
//!
//! The layout is flat master–detail and self-explanatory: no explanatory
//! caption text, no nested card frames, one primary accent action.

#[path = "win32_d2d.rs"]
mod d2d;

use super::OVERLAY_WINDOW;
use d2d::{mix_rgba, palette, D2dRenderer, Rgba};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush,
    DeleteDC, DeleteObject, EndPaint, InvalidateRect, MonitorFromPoint, ScreenToClient,
    SelectObject, SetBkColor, SetTextColor, UpdateWindow, ANTIALIASED_QUALITY, HBRUSH, HDC, HFONT,
    HGDIOBJ, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Controls::{EM_SETMARGINS, EM_SETRECT, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, IsWindow, KillTimer,
    LoadCursorW, LoadImageW, PostQuitMessage, RegisterClassW, SendMessageW, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, CREATESTRUCTW,
    CS_HREDRAW, CS_VREDRAW, EC_LEFTMARGIN, EC_RIGHTMARGIN, EN_KILLFOCUS, EN_SETFOCUS,
    ES_AUTOVSCROLL, ES_MULTILINE, ES_WANTRETURN, GWLP_USERDATA, HICON, HMENU, HTCAPTION, HTCLIENT,
    IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE, MSG, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE,
    SWP_NOZORDER, SW_SHOWDEFAULT, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COMMAND, WM_CREATE,
    WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_NCCREATE, WM_NCHITTEST, WM_PAINT, WM_SETFONT, WM_SIZE, WM_TIMER, WNDCLASSW,
    WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP, WS_VISIBLE,
};

use super::motion::{Easing, Motion, DURATION_FASTER_MS, DURATION_NORMAL_MS, FRAME_INTERVAL_MS};
use super::{
    copy_gate, cycle_confirmation_index, draft_requires_copy_confirmation, CopyGate, CustomerCard,
    OverlayAction, OverlayState,
};

const TIMER_NOTICE: usize = 1;
const TIMER_ANIM: usize = 2;
const WM_APP_REFRESH: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
const ID_COPY_BUTTON: isize = 2001;
const ID_DISMISS_BUTTON: isize = 2002;
const ID_CLOSE_BUTTON: isize = 2003;
const ID_NEXT_DRAFT_BUTTON: isize = 2004;
const ID_EXPAND_BUTTON: isize = 2005;
const ID_PREV_DRAFT_BUTTON: isize = 2006;
const ID_PREV_CONFIRM_BUTTON: isize = 2007;
const ID_NEXT_CONFIRM_BUTTON: isize = 2008;
const ID_ROW_BASE: isize = 2100;
const ID_DRAFT_EDIT: usize = 1001;

const CUSTOMER_ROWS: usize = 5;
const WINDOW_WIDTH: i32 = 400;
const WINDOW_HEIGHT: i32 = 280;
const WINDOW_HEIGHT_EXPANDED: i32 = 516;
/// WinUI `ControlCornerRadius` / Slint Fluent `border-radius: 4px`.
const CONTROL_RADIUS: f32 = 4.0;
/// Slint `FluentSizeSettings.item-height` = 40px, with 4px row spacing.
const ROW_HEIGHT: f32 = 40.0;
const ROW_STEP: f32 = 44.0;
const ROW_START_Y: f32 = 288.0;

static BACKGROUND_BRUSH: AtomicIsize = AtomicIsize::new(0);
static FIELD_IDLE_BRUSH: AtomicIsize = AtomicIsize::new(0);
static FIELD_FOCUS_BRUSH: AtomicIsize = AtomicIsize::new(0);
static APP_DPI: AtomicU32 = AtomicU32::new(96);

fn dpi_scale() -> f32 {
    APP_DPI.load(Ordering::Acquire).max(96) as f32 / 96.0
}

/// Scale a logical 96-DPI integer value to physical pixels.
fn dp(value: i32) -> i32 {
    ((value as f32 * dpi_scale()).round() as i32).max(1)
}

/// Scale a logical 96-DPI float value to physical pixels.
fn dp_f(value: f32) -> i32 {
    (value * dpi_scale()).round() as i32
}

fn set_current_thread_priority_highest() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };

    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

fn enable_per_monitor_dpi() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let point = POINT {
            x: GetSystemMetrics(SM_CXSCREEN) - 1,
            y: GetSystemMetrics(SM_CYSCREEN) - 1,
        };
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        let dpi = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
            .map(|_| dpi_x.max(dpi_y))
            .unwrap_or_else(|_| GetDpiForSystem())
            .max(96);
        APP_DPI.store(dpi, Ordering::Release);
    }
}

fn gdi_color(color: Rgba) -> COLORREF {
    COLORREF(((color.2 as u32) << 16) | ((color.1 as u32) << 8) | color.0 as u32)
}

/// Logical 96-DPI rectangle used by Direct2D painting and hit testing.
#[derive(Debug, Clone, Copy)]
struct LRect {
    l: f32,
    t: f32,
    w: f32,
    h: f32,
}

impl LRect {
    const fn new(l: f32, t: f32, w: f32, h: f32) -> Self {
        Self { l, t, w, h }
    }

    fn cx(self) -> f32 {
        self.l + self.w / 2.0
    }

    fn cy(self) -> f32 {
        self.t + self.h / 2.0
    }

    fn r(self) -> f32 {
        self.l + self.w
    }

    fn b(self) -> f32 {
        self.t + self.h
    }

    fn contains(self, point: POINT) -> bool {
        let scale = dpi_scale();
        let x = point.x as f32 / scale;
        let y = point.y as f32 / scale;
        x >= self.l && x < self.r() && y >= self.t && y < self.b()
    }
}

fn surface_rect() -> LRect {
    LRect::new(16.0, 112.0, 368.0, 84.0)
}

fn edit_control_rect() -> LRect {
    LRect::new(18.0, 115.0, 364.0, 75.0)
}

fn expand_rect() -> LRect {
    LRect::new(316.0, 8.0, 32.0, 32.0)
}

fn close_rect() -> LRect {
    LRect::new(352.0, 8.0, 32.0, 32.0)
}

fn prev_draft_rect() -> LRect {
    LRect::new(16.0, 230.0, 28.0, 32.0)
}

fn version_label_rect() -> LRect {
    LRect::new(44.0, 230.0, 32.0, 32.0)
}

fn next_draft_rect() -> LRect {
    LRect::new(76.0, 230.0, 28.0, 32.0)
}

fn dismiss_rect() -> LRect {
    LRect::new(192.0, 230.0, 84.0, 32.0)
}

fn copy_rect() -> LRect {
    LRect::new(288.0, 230.0, 96.0, 32.0)
}

fn prev_confirm_rect() -> LRect {
    LRect::new(304.0, 201.0, 26.0, 22.0)
}

fn confirm_index_rect() -> LRect {
    LRect::new(330.0, 201.0, 28.0, 22.0)
}

fn next_confirm_rect() -> LRect {
    LRect::new(358.0, 201.0, 26.0, 22.0)
}

fn row_rect(index: usize) -> LRect {
    LRect::new(
        8.0,
        ROW_START_Y + index as f32 * ROW_STEP,
        384.0,
        ROW_HEIGHT,
    )
}

struct App {
    state: Arc<Mutex<OverlayState>>,
    d2d: Option<D2dRenderer>,
    draft: HWND,
    body_font: HFONT,
    customers: Vec<CustomerCard>,
    last_customer: String,
    last_draft: String,
    last_status: String,
    last_confirmations: Vec<String>,
    confirmation_index: usize,
    copy_armed_key: Option<(Option<String>, String)>,
    display_avatar: String,
    version_label: String,
    has_versions: bool,
    active_push_id: Option<String>,
    preview_key: Option<String>,
    highlight_key: Option<String>,
    expanded: bool,
    expand_motion: Motion,
    enter_motion: Motion,
    hover_motion: Motion,
    hover_button: isize,
    pressed_button: isize,
    notice_text: Option<String>,
    notice_until: Option<Instant>,
    animating: bool,
    tracking_mouse: bool,
    last_height: i32,
}

pub(super) fn run(
    state: Arc<Mutex<OverlayState>>,
    preview: bool,
) -> std::result::Result<(), String> {
    run_native(state, preview).map_err(|error| error.to_string())
}

fn run_native(state: Arc<Mutex<OverlayState>>, preview: bool) -> Result<()> {
    set_current_thread_priority_highest();
    enable_per_monitor_dpi();
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let instance: windows::Win32::Foundation::HINSTANCE = instance.into();
        let class_name = w!("CsAgentOverlayWindow");
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: LoadImageW(
                Some(instance),
                PCWSTR::null(),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE,
            )
            .map(|icon| HICON(icon.0))
            .unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: background_brush(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
        };
        RegisterClassW(&class);

        let now = Instant::now();
        let mut expand_motion = Motion::new(if preview { 1.0 } else { 0.0 });
        expand_motion.set_target(
            if preview { 1.0 } else { 0.0 },
            DURATION_NORMAL_MS,
            Easing::Enter,
            now,
        );
        let mut enter_motion = Motion::new(0.0);
        enter_motion.set_target(1.0, DURATION_NORMAL_MS, Easing::Enter, now);
        let initial_height = dp(if preview {
            WINDOW_HEIGHT_EXPANDED
        } else {
            WINDOW_HEIGHT
        });
        let dpi = APP_DPI.load(Ordering::Acquire) as f32;
        let app = Box::new(App {
            state,
            d2d: Some(D2dRenderer::new(dpi)),
            draft: HWND::default(),
            body_font: create_edit_font(dpi),
            customers: Vec::new(),
            last_customer: String::new(),
            last_draft: String::new(),
            last_status: String::new(),
            last_confirmations: Vec::new(),
            confirmation_index: 0,
            copy_armed_key: None,
            display_avatar: "客".to_string(),
            version_label: String::new(),
            has_versions: false,
            active_push_id: None,
            preview_key: None,
            highlight_key: None,
            expanded: preview,
            expand_motion,
            enter_motion,
            hover_motion: Motion::new(0.0),
            hover_button: 0,
            pressed_button: 0,
            notice_text: None,
            notice_until: None,
            animating: false,
            tracking_mouse: false,
            last_height: initial_height,
        });
        let app_pointer = Box::into_raw(app);

        let window_width = dp(WINDOW_WIDTH);
        let window_height = initial_height;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name,
            w!("AI 客服助手"),
            WS_POPUP | WS_VISIBLE,
            screen_origin_x(),
            screen_origin_y(window_height),
            window_width,
            window_height,
            None,
            None,
            Some(instance),
            Some(app_pointer as *const core::ffi::c_void),
        )?;
        OVERLAY_WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
        let window_dpi = GetDpiForWindow(hwnd).max(96);
        let monitor_dpi = APP_DPI.load(Ordering::Acquire);
        let settled_dpi = window_dpi.max(monitor_dpi);
        APP_DPI.store(settled_dpi, Ordering::Release);

        // Dark title bar / border context + Windows 11 rounded window corners.
        let dark_mode: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_mode as *const i32 as *const core::ffi::c_void,
            std::mem::size_of_val(&dark_mode) as u32,
        );
        let corner_preference = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner_preference as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&corner_preference) as u32,
        );

        if let Some(app_ptr) = app_ref(hwnd) {
            let app_mut = &mut *app_ptr;
            if let Some(renderer) = app_mut.d2d.as_mut() {
                renderer.set_dpi(settled_dpi as f32);
            }
            apply_edit_font(app_mut, settled_dpi as f32);
            apply_edit_layout(app_mut);
        }

        let _ = ShowWindow(hwnd, SW_SHOWDEFAULT);
        let _ = UpdateWindow(hwnd);
        position_window(hwnd, &*app_pointer);
        if preview {
            if let Ok(path) = std::env::var("CS_AGENT_PREVIEW_READY") {
                let _ = std::fs::write(path, "ready");
            }
        }

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }

        let mut boxed = Box::from_raw(app_pointer);
        let _ = DeleteObject(HGDIOBJ::from(boxed.body_font));
        boxed.body_font = HFONT::default();
        Ok(())
    }
}

fn screen_origin_x() -> i32 {
    unsafe { GetSystemMetrics(SM_CXSCREEN) - dp(WINDOW_WIDTH) - dp(28) }
}

fn screen_origin_y(window_height: i32) -> i32 {
    unsafe { GetSystemMetrics(SM_CYSCREEN) - window_height - dp(40) }
}

unsafe fn app_ref(hwnd: HWND) -> Option<*mut App> {
    let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if pointer == 0 {
        None
    } else {
        Some(pointer as *mut App)
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(lparam.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }

    let Some(pointer) = app_ref(hwnd) else {
        return DefWindowProcW(hwnd, message, wparam, lparam);
    };
    let app = &mut *pointer;

    match message {
        WM_NCHITTEST => {
            let mut point = point_from_lparam(lparam);
            let _ = ScreenToClient(hwnd, &mut point);
            if button_at(point, app).is_some() || surface_rect().contains(point) {
                LRESULT(HTCLIENT as isize)
            } else {
                LRESULT(HTCAPTION as isize)
            }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
            let focused = GetFocus() == app.draft;
            let bg = if focused {
                palette::FIELD_FOCUS_SOLID
            } else {
                palette::FIELD_IDLE_SOLID
            };
            SetTextColor(hdc, gdi_color(palette::TEXT_PRIMARY));
            SetBkColor(hdc, gdi_color(bg));
            let brush = if focused {
                cached_brush(&FIELD_FOCUS_BRUSH, bg)
            } else {
                cached_brush(&FIELD_IDLE_BRUSH, bg)
            };
            LRESULT(brush.0 as isize)
        }
        WM_PAINT => {
            paint_window(hwnd, app);
            LRESULT(0)
        }
        WM_CREATE => {
            create_components(app, hwnd);
            refresh_state(app, hwnd);
            start_anim(app, hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_NOTICE => {
            refresh_state(app, hwnd);
            tick_notice(app, hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ANIM => {
            tick_anim(app, hwnd);
            LRESULT(0)
        }
        WM_APP_REFRESH => {
            refresh_state(app, hwnd);
            tick_notice(app, hwnd);
            if let Ok(mut state) = app.state.lock() {
                state.refresh_handled_at = Some(std::time::SystemTime::now());
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = ((wparam.0 & 0xffff) as u32).max(96);
            APP_DPI.store(dpi, Ordering::Release);
            if let Some(renderer) = app.d2d.as_mut() {
                renderer.set_dpi(dpi as f32);
            }
            apply_edit_font(app, dpi as f32);
            apply_edit_layout(app);
            app.last_height = current_height(app);
            position_window(hwnd, app);
            let _ = InvalidateRect(Some(hwnd), None, true);
            LRESULT(0)
        }
        WM_SIZE => {
            apply_edit_layout(app);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if !app.tracking_mouse {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut track).is_ok() {
                    app.tracking_mouse = true;
                }
            }
            let point = point_from_lparam(lparam);
            let hover = button_at(point, app).unwrap_or(0);
            if hover != app.hover_button {
                app.hover_button = hover;
                app.hover_motion.set_target(
                    if hover != 0 { 1.0 } else { 0.0 },
                    DURATION_FASTER_MS,
                    if hover != 0 {
                        Easing::Enter
                    } else {
                        Easing::Exit
                    },
                    Instant::now(),
                );
                start_anim(app, hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            app.tracking_mouse = false;
            app.hover_button = 0;
            app.hover_motion
                .set_target(0.0, DURATION_FASTER_MS, Easing::Exit, Instant::now());
            start_anim(app, hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let point = point_from_lparam(lparam);
            if button_at(point, app).is_none()
                && surface_rect().contains(point)
                && GetFocus() != app.draft
            {
                let _ = SetFocus(Some(app.draft));
            }
            if let Some(button) = button_at(point, app) {
                app.pressed_button = button;
                SetCapture(hwnd);
                start_anim(app, hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let pressed = app.pressed_button;
            if pressed != 0 {
                app.pressed_button = 0;
                let _ = ReleaseCapture();
                let point = point_from_lparam(lparam);
                if button_at(point, app) == Some(pressed) {
                    handle_action(app, hwnd, pressed);
                }
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xffff;
            let notify = ((wparam.0 >> 16) & 0xffff) as u32;
            if id == ID_DRAFT_EDIT {
                if notify == EN_SETFOCUS || notify == EN_KILLFOCUS {
                    let _ = InvalidateRect(Some(app.draft), None, true);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            let command = id as isize;
            if command == ID_COPY_BUTTON
                || command == ID_DISMISS_BUTTON
                || command == ID_NEXT_DRAFT_BUTTON
                || command == ID_PREV_DRAFT_BUTTON
                || command == ID_PREV_CONFIRM_BUTTON
                || command == ID_NEXT_CONFIRM_BUTTON
                || command == ID_EXPAND_BUTTON
            {
                handle_action(app, hwnd, command);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_NOTICE);
            let _ = KillTimer(Some(hwnd), TIMER_ANIM);
            OVERLAY_WINDOW.store(0, Ordering::SeqCst);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

unsafe fn create_components(app: &mut App, hwnd: HWND) {
    let instance = GetModuleHandleW(None).unwrap_or_default();
    let instance: windows::Win32::Foundation::HINSTANCE = instance.into();
    let edit_rect = edit_control_rect();
    let width = dp_f(edit_rect.w);
    let height = dp_f(edit_rect.h);
    app.draft = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("EDIT"),
        w!(""),
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WINDOW_STYLE(ES_AUTOVSCROLL as u32)
            | WINDOW_STYLE(ES_MULTILINE as u32)
            | WINDOW_STYLE(ES_WANTRETURN as u32),
        dp_f(edit_rect.l),
        dp_f(edit_rect.t),
        width,
        height,
        Some(hwnd),
        Some(HMENU(ID_DRAFT_EDIT as *mut core::ffi::c_void)),
        Some(instance),
        None,
    )
    .unwrap_or_default();
    apply_edit_font(app, APP_DPI.load(Ordering::Acquire) as f32);
    apply_edit_layout(app);
}

unsafe fn apply_edit_font(app: &mut App, dpi: f32) {
    if app.draft.0.is_null() {
        return;
    }
    let old = app.body_font;
    app.body_font = create_edit_font(dpi);
    SendMessageW(
        app.draft,
        WM_SETFONT,
        Some(WPARAM(app.body_font.0 as usize)),
        Some(LPARAM(1)),
    );
    if !old.0.is_null() {
        let _ = DeleteObject(HGDIOBJ::from(old));
    }
}

unsafe fn apply_edit_layout(app: &mut App) {
    if app.draft.0.is_null() {
        return;
    }
    let rect = edit_control_rect();
    let x = dp_f(rect.l);
    let y = dp_f(rect.t);
    let width = dp_f(rect.w);
    let height = dp_f(rect.h);
    let _ = SetWindowPos(
        app.draft,
        None,
        x,
        y,
        width,
        height,
        SWP_NOACTIVATE | SWP_NOZORDER,
    );
    let left_margin = dp(10);
    SendMessageW(
        app.draft,
        EM_SETMARGINS,
        Some(WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize)),
        Some(LPARAM(
            (((left_margin as u32) & 0xffff) | (((left_margin as u32) & 0xffff) << 16)) as isize,
        )),
    );
    let format_rect = RECT {
        left: left_margin,
        top: dp(4),
        right: width - left_margin,
        bottom: height,
    };
    SendMessageW(
        app.draft,
        EM_SETRECT,
        Some(WPARAM(0)),
        Some(LPARAM(&format_rect as *const RECT as isize)),
    );
}

fn create_edit_font(dpi: f32) -> HFONT {
    unsafe {
        let height = -((14.0_f32 * dpi.max(96.0) / 96.0).round() as i32).max(1);
        CreateFontW(
            height,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::DEFAULT_CHARSET,
            windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        )
    }
}

struct ViewSnapshot {
    customer: String,
    draft: String,
    status: String,
    confirmations: Vec<String>,
    avatar: String,
    version_label: String,
    has_versions: bool,
    push_id: Option<String>,
    preview_key: Option<String>,
    highlight_key: Option<String>,
    customers: Vec<CustomerCard>,
}

unsafe fn refresh_state(app: &mut App, hwnd: HWND) -> bool {
    let snapshot = {
        let mut state = app.state.lock().expect("overlay mutex poisoned");
        if let Some(expiry) = state.notice_until {
            if Instant::now() >= expiry {
                state.notice_until = None;
            }
        }
        let customers = state.customers.clone();
        let focus_key = state.focused_session_key.clone();
        let requested_preview = state.preview_session_key.clone();
        // A preview is active only when it points at a real, non-focused card.
        let preview_card = requested_preview.as_deref().and_then(|key| {
            customers
                .iter()
                .find(|card| card.session_key == key)
                .filter(|card| Some(card.session_key.as_str()) != focus_key.as_deref())
        });

        if let Some(card) = preview_card {
            let selected_key = card.session_key.clone();
            ViewSnapshot {
                customer: card.customer_text.clone(),
                draft: card.draft.clone(),
                status: card.status.clone(),
                confirmations: Vec::new(),
                avatar: card.avatar_label.clone(),
                version_label: String::new(),
                has_versions: false,
                push_id: card.push_id.clone(),
                preview_key: Some(selected_key.clone()),
                highlight_key: Some(selected_key),
                customers,
            }
        } else {
            let status = if state.status.is_empty() {
                if state.draft.trim().is_empty() {
                    "等待买家消息".to_string()
                } else {
                    "待回复".to_string()
                }
            } else {
                state.status.clone()
            };
            let avatar = focus_key
                .as_deref()
                .and_then(|fk| customers.iter().find(|c| c.session_key == fk))
                .map(|c| c.avatar_label.clone())
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_else(|| "客".to_string());
            let highlight = requested_preview
                .filter(|key| customers.iter().any(|card| &card.session_key == key))
                .or_else(|| focus_key.clone());
            ViewSnapshot {
                customer: state.customer_text.clone(),
                draft: state.active_draft().to_string(),
                status,
                confirmations: state.confirmation_items.clone(),
                avatar,
                version_label: state.version_label(),
                has_versions: state.reply_drafts.len() > 1,
                push_id: state.current_push_id.clone(),
                preview_key: None,
                highlight_key: highlight,
                customers,
            }
        }
    };

    let mut changed = false;
    if snapshot.customers != app.customers {
        app.customers = snapshot.customers;
        changed = true;
    }
    if snapshot.customer != app.last_customer {
        app.last_customer = snapshot.customer;
        changed = true;
    }
    if snapshot.draft != app.last_draft {
        set_control_text(app.draft, &snapshot.draft);
        app.last_draft = snapshot.draft;
        changed = true;
    }
    if snapshot.status != app.last_status {
        app.last_status = snapshot.status;
        changed = true;
    }
    if snapshot.confirmations != app.last_confirmations {
        app.last_confirmations = snapshot.confirmations;
        app.confirmation_index = 0;
        changed = true;
    }
    if app.confirmation_index >= app.last_confirmations.len() {
        app.confirmation_index = 0;
    }
    if snapshot.avatar != app.display_avatar {
        app.display_avatar = snapshot.avatar;
        changed = true;
    }
    if snapshot.version_label != app.version_label || snapshot.has_versions != app.has_versions {
        app.version_label = snapshot.version_label;
        app.has_versions = snapshot.has_versions;
        changed = true;
    }
    if snapshot.push_id != app.active_push_id
        || snapshot.preview_key != app.preview_key
        || snapshot.highlight_key != app.highlight_key
    {
        app.active_push_id = snapshot.push_id;
        app.preview_key = snapshot.preview_key;
        app.highlight_key = snapshot.highlight_key;
        changed = true;
    }

    if changed {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    changed
}

unsafe fn tick_notice(app: &mut App, hwnd: HWND) {
    match app.notice_until {
        Some(until) if Instant::now() >= until => {
            app.notice_text = None;
            app.notice_until = None;
            let _ = KillTimer(Some(hwnd), TIMER_NOTICE);
        }
        Some(until) => {
            let remaining = until
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, u32::MAX as u128) as u32;
            SetTimer(Some(hwnd), TIMER_NOTICE, remaining, None);
        }
        None => {
            let _ = KillTimer(Some(hwnd), TIMER_NOTICE);
        }
    }
}

unsafe fn start_anim(app: &mut App, hwnd: HWND) {
    if !app.animating {
        SetTimer(Some(hwnd), TIMER_ANIM, FRAME_INTERVAL_MS as u32, None);
        app.animating = true;
    }
}

fn current_height(app: &App) -> i32 {
    let collapsed = dp(WINDOW_HEIGHT);
    let expanded = dp(WINDOW_HEIGHT_EXPANDED);
    collapsed + ((expanded - collapsed) as f32 * app.expand_motion.value()).round() as i32
}

unsafe fn position_window(hwnd: HWND, app: &App) {
    let height = current_height(app);
    let width = dp(WINDOW_WIDTH);
    let _ = SetWindowPos(
        hwnd,
        None,
        screen_origin_x(),
        screen_origin_y(height),
        width,
        height,
        SWP_NOACTIVATE | SWP_NOZORDER,
    );
}

unsafe fn tick_anim(app: &mut App, hwnd: HWND) {
    let now = Instant::now();
    let mut active = app.enter_motion.tick(now);
    active |= app.expand_motion.tick(now);
    active |= app.hover_motion.tick(now);

    let height = current_height(app);
    if height != app.last_height {
        app.last_height = height;
        position_window(hwnd, app);
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
    if !active {
        let _ = KillTimer(Some(hwnd), TIMER_ANIM);
        app.animating = false;
    }
}

unsafe fn paint_window(hwnd: HWND, app: &mut App) {
    let mut paint = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut paint);
    let mut client = RECT::default();
    let _ = GetClientRect(hwnd, &mut client);
    let width = (client.right - client.left).max(1);
    let height = (client.bottom - client.top).max(1);

    let memory_dc = CreateCompatibleDC(Some(hdc));
    let memory_bitmap = CreateCompatibleBitmap(hdc, width, height);
    let old_bitmap = SelectObject(memory_dc, HGDIOBJ::from(memory_bitmap));

    if let Some(mut renderer) = app.d2d.take() {
        renderer.render_frame(memory_dc, width, height, |d| draw_layout(d, app));
        app.d2d = Some(renderer);
    }

    let _ = BitBlt(hdc, 0, 0, width, height, Some(memory_dc), 0, 0, SRCCOPY);
    SelectObject(memory_dc, old_bitmap);
    let _ = DeleteObject(HGDIOBJ::from(memory_bitmap));
    let _ = DeleteDC(memory_dc);
    let _ = EndPaint(hwnd, &paint);
}

fn draw_layout(d: &mut D2dRenderer, app: &App) {
    // 1. App bar: title on the left, compact status indicator and icon buttons on the right.
    d.text(
        "title",
        "AI 客服助手",
        16.0,
        0.0,
        180.0,
        48.0,
        palette::TEXT_PRIMARY,
    );
    let status = if app.last_status.is_empty() {
        "等待买家消息"
    } else {
        app.last_status.as_str()
    };
    let dot_color = status_dot_color(status, status == "需人工确认");
    d.circle(214.0, 24.0, 6.5, dot_color.with_alpha_mul(0.16));
    d.circle(214.0, 24.0, 3.5, dot_color);
    d.text(
        "status",
        status,
        224.0,
        0.0,
        84.0,
        48.0,
        palette::TEXT_SECONDARY,
    );

    draw_icon_button(d, app, ID_EXPAND_BUTTON);
    draw_icon_button(d, app, ID_CLOSE_BUTTON);

    d.fill_rect(0.0, 48.0, WINDOW_WIDTH as f32, 1.0, palette::DIVIDER);
    let enter = app.enter_motion.value();
    if enter < 0.999 {
        let accent_alpha = (1.0 - enter) * 0.9 + 0.1;
        d.fill_rect(
            0.0,
            47.5,
            WINDOW_WIDTH as f32 * enter,
            2.0,
            palette::ACCENT.with_alpha_mul(accent_alpha),
        );
    }

    // 2. Buyer request: circular identity tag + wrapped message, no card frame.
    let avatar_label = if app.display_avatar.trim().is_empty() {
        "客"
    } else {
        app.display_avatar.as_str()
    };
    d.circle(32.0, 79.0, 15.0, palette::ACCENT_SOFT_BG);
    d.text(
        "avatar",
        avatar_label,
        17.0,
        64.0,
        30.0,
        30.0,
        palette::ACCENT,
    );
    if !app.last_customer.trim().is_empty() {
        d.text(
            "body",
            &app.last_customer,
            56.0,
            56.0,
            328.0,
            46.0,
            palette::TEXT_PRIMARY,
        );
    }

    // 3. Reply draft surface: 4px rounded input, Slint focus underline, Win32 EDIT inside.
    let focused = unsafe { GetFocus() == app.draft };
    let surface = surface_rect();
    let surface_fill = if focused {
        palette::FIELD_FOCUS_SOLID
    } else {
        palette::FIELD_IDLE_SOLID
    };
    d.rrect(
        surface.l,
        surface.t,
        surface.w,
        surface.h,
        CONTROL_RADIUS,
        Some(surface_fill),
        Some((palette::BORDER, 1.0)),
    );
    if focused {
        // Slint lineedit.slint underline: x = radius, width = width - 2*radius, height = 2.
        d.rrect(
            surface.l + CONTROL_RADIUS,
            surface.b() - 2.0,
            surface.w - 2.0 * CONTROL_RADIUS,
            2.0,
            1.0,
            Some(palette::ACCENT),
            None,
        );
    }

    // 4. Human-in-the-loop confirmation slot (fixed slot so buttons never jump).
    if !app.last_confirmations.is_empty() {
        let idx = app.confirmation_index.min(app.last_confirmations.len() - 1);
        let total = app.last_confirmations.len();
        d.circle(23.0, 212.0, 6.5, palette::CAUTION);
        d.icon_line(23.0, 208.8, 23.0, 212.5, 1.8, palette::CAUTION_GLYPH);
        d.circle(23.0, 215.2, 1.1, palette::CAUTION_GLYPH);
        let text_w = if total > 1 { 264.0 } else { 348.0 };
        d.text(
            "caption",
            &app.last_confirmations[idx],
            36.0,
            201.0,
            text_w,
            22.0,
            palette::TEXT_PRIMARY,
        );
        if total > 1 {
            draw_icon_button(d, app, ID_PREV_CONFIRM_BUTTON);
            let label = format!("{}/{}", idx + 1, total);
            let rect = confirm_index_rect();
            d.text(
                "numeric",
                &label,
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                palette::TEXT_SECONDARY,
            );
            draw_icon_button(d, app, ID_NEXT_CONFIRM_BUTTON);
        }
    }

    // 5. Command row: version stepper on the left, secondary + primary actions on the right.
    if app.has_versions {
        draw_icon_button(d, app, ID_PREV_DRAFT_BUTTON);
        let label = version_label_rect();
        d.text(
            "numeric",
            &app.version_label,
            label.l,
            label.t,
            label.w,
            label.h,
            palette::TEXT_SECONDARY,
        );
        draw_icon_button(d, app, ID_NEXT_DRAFT_BUTTON);
    }
    draw_text_button(d, app, ID_DISMISS_BUTTON);
    draw_text_button(d, app, ID_COPY_BUTTON);

    // 6. Multi-customer master list (expanded).
    if app.expand_motion.value() > 0.001 {
        draw_expanded_list(d, app);
    }
}

fn draw_expanded_list(d: &mut D2dRenderer, app: &App) {
    let reveal = app.expand_motion.value();
    d.fill_rect(
        0.0,
        ROW_START_Y - 8.0,
        WINDOW_WIDTH as f32,
        1.0,
        palette::DIVIDER.with_alpha_mul(reveal),
    );

    let window_logical_h =
        (WINDOW_HEIGHT as f32) + ((WINDOW_HEIGHT_EXPANDED - WINDOW_HEIGHT) as f32) * reveal;

    for index in 0..CUSTOMER_ROWS {
        let Some(card) = app.customers.get(index) else {
            break;
        };
        let base_row = row_rect(index);
        if base_row.t >= window_logical_h {
            break;
        }
        // Staggered reveal: each row fades in and settles upward slightly.
        let stagger = ((reveal - index as f32 * 0.08) / 0.6).clamp(0.0, 1.0);
        let offset = (1.0 - Easing::Enter.apply(stagger)) * 8.0;
        let row = LRect::new(base_row.l, base_row.t + offset, base_row.w, base_row.h);
        let selected = app
            .highlight_key
            .as_deref()
            .is_some_and(|key| key == card.session_key);

        let row_id = ID_ROW_BASE + index as isize;
        let hover_t = if app.hover_button == row_id {
            app.hover_motion.value()
        } else {
            0.0
        };
        if selected {
            d.rrect(
                row.l,
                row.t,
                row.w,
                row.h,
                CONTROL_RADIUS,
                Some(palette::ROW_SELECTED.with_alpha_mul(stagger)),
                None,
            );
            // WinUI ListViewItem 3x16 accent selection indicator.
            d.rrect(
                row.l + 2.0,
                row.cy() - 8.0,
                3.0,
                16.0,
                1.5,
                Some(palette::ACCENT.with_alpha_mul(stagger)),
                None,
            );
        } else if hover_t > 0.001 {
            d.rrect(
                row.l,
                row.t,
                row.w,
                row.h,
                CONTROL_RADIUS,
                Some(palette::CONTROL_HOVER.with_alpha_mul(hover_t * stagger)),
                None,
            );
        }

        // Avatar disc.
        let avatar_cx = row.l + 22.0;
        let avatar_cy = row.cy();
        d.circle(
            avatar_cx,
            avatar_cy,
            13.0,
            if selected {
                palette::ACCENT_SOFT_BG.with_alpha_mul(stagger)
            } else {
                palette::CONTROL_FILL.with_alpha_mul(stagger)
            },
        );
        let avatar_text_color = if selected {
            palette::ACCENT
        } else {
            palette::TEXT_SECONDARY
        };
        let avatar_text = if card.avatar_label.trim().is_empty() {
            "客"
        } else {
            card.avatar_label.as_str()
        };
        d.text(
            "avatar",
            avatar_text,
            avatar_cx - 13.0,
            avatar_cy - 13.0,
            26.0,
            26.0,
            avatar_text_color.with_alpha_mul(stagger),
        );

        // Two-line content: buyer message + draft (no "建议：" prefix).
        let text_l = row.l + 44.0;
        let text_w = (row.r() - 28.0) - text_l;
        if !card.customer_text.trim().is_empty() {
            d.text(
                "row_message",
                &card.customer_text,
                text_l,
                row.t + 3.0,
                text_w,
                17.0,
                palette::TEXT_PRIMARY.with_alpha_mul(stagger),
            );
        }
        if card.draft.trim().is_empty() {
            d.text(
                "row_draft",
                &card.status,
                text_l,
                row.t + 20.0,
                text_w,
                16.0,
                palette::TEXT_TERTIARY.with_alpha_mul(stagger),
            );
        } else {
            d.text(
                "row_draft",
                &card.draft,
                text_l,
                row.t + 20.0,
                text_w,
                16.0,
                palette::TEXT_SECONDARY.with_alpha_mul(stagger),
            );
        }

        // Status dot on the right edge.
        let dot_color = status_dot_color(&card.status, card.requires_ack);
        d.circle(
            row.r() - 14.0,
            row.cy(),
            3.5,
            dot_color.with_alpha_mul(stagger),
        );
    }
}

fn draw_text_button(d: &mut D2dRenderer, app: &App, id: isize) {
    let rect = match id {
        ID_COPY_BUTTON => copy_rect(),
        _ => dismiss_rect(),
    };
    let hovered = app.hover_button == id;
    let pressed = app.pressed_button == id;
    let hover_t = if hovered {
        app.hover_motion.value()
    } else {
        0.0
    };

    if id == ID_COPY_BUTTON {
        let has_notice = app.notice_text.is_some();
        let draft_empty = app.last_draft.trim().is_empty();
        if has_notice {
            // Local confirmation without mutating backend session status.
            let fill = if pressed {
                mix_rgba(palette::SUCCESS, palette::TEXT_PRIMARY, 0.18)
            } else if hover_t > 0.0 {
                mix_rgba(palette::SUCCESS, palette::TEXT_PRIMARY, 0.1 * hover_t)
            } else {
                palette::SUCCESS
            };
            d.rrect(
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                CONTROL_RADIUS,
                Some(fill),
                None,
            );
            d.text(
                "button",
                app.notice_text.as_deref().unwrap_or("已复制"),
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                palette::CAUTION_GLYPH,
            );
            return;
        }
        if draft_empty {
            d.rrect(
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                CONTROL_RADIUS,
                Some(palette::CONTROL_FILL),
                Some((palette::BORDER, 1.0)),
            );
            d.text(
                "button",
                "复制",
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                palette::TEXT_TERTIARY,
            );
            return;
        }

        if is_copy_armed(app) {
            let fill = if pressed {
                mix_rgba(palette::CAUTION, palette::TEXT_PRIMARY, 0.15)
            } else if hover_t > 0.0 {
                mix_rgba(palette::CAUTION, palette::CONTROL_HOVER, 0.35 * hover_t)
            } else {
                palette::CAUTION
            };
            d.rrect(
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                CONTROL_RADIUS,
                Some(fill),
                None,
            );
            d.text(
                "button",
                "确认复制",
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                palette::CAUTION_GLYPH,
            );
            return;
        }

        let fill = if pressed {
            palette::ACCENT_PRESSED
        } else if hover_t > 0.0 {
            mix_rgba(palette::ACCENT, palette::ACCENT_HOVER, hover_t)
        } else {
            palette::ACCENT
        };
        d.rrect(
            rect.l,
            rect.t,
            rect.w,
            rect.h,
            CONTROL_RADIUS,
            Some(fill),
            None,
        );
        d.text(
            "button",
            "复制",
            rect.l,
            rect.t,
            rect.w,
            rect.h,
            palette::TEXT_ON_ACCENT,
        );
        return;
    }

    let fill = if pressed {
        palette::CONTROL_PRESSED
    } else {
        mix_rgba(palette::CONTROL_FILL, palette::CONTROL_HOVER, hover_t)
    };
    d.rrect(
        rect.l,
        rect.t,
        rect.w,
        rect.h,
        CONTROL_RADIUS,
        Some(fill),
        Some((palette::BORDER, 1.0)),
    );
    d.text(
        "button",
        "忽略",
        rect.l,
        rect.t,
        rect.w,
        rect.h,
        palette::TEXT_PRIMARY,
    );
}

fn draw_icon_button(d: &mut D2dRenderer, app: &App, id: isize) {
    let (rect, fill) = match id {
        ID_EXPAND_BUTTON => {
            let r = expand_rect();
            (r, icon_button_fill(app, id, palette::CONTROL_FILL))
        }
        ID_CLOSE_BUTTON => {
            let r = close_rect();
            (r, icon_button_fill(app, id, palette::CONTROL_FILL))
        }
        ID_PREV_DRAFT_BUTTON if app.has_versions => (
            prev_draft_rect(),
            icon_button_fill(app, id, palette::CONTROL_FILL),
        ),
        ID_NEXT_DRAFT_BUTTON if app.has_versions => (
            next_draft_rect(),
            icon_button_fill(app, id, palette::CONTROL_FILL),
        ),
        ID_PREV_CONFIRM_BUTTON if app.last_confirmations.len() > 1 => (
            prev_confirm_rect(),
            icon_button_fill(app, id, palette::CONTROL_FILL),
        ),
        ID_NEXT_CONFIRM_BUTTON if app.last_confirmations.len() > 1 => (
            next_confirm_rect(),
            icon_button_fill(app, id, palette::CONTROL_FILL),
        ),
        _ => return,
    };

    if id == ID_CLOSE_BUTTON {
        let hovered = app.hover_button == id;
        let pressed = app.pressed_button == id;
        if hovered || pressed {
            let fill = if pressed {
                Rgba::argb(0xcc, 0xc42b1c)
            } else {
                palette::CLOSE_HOVER
            };
            d.rrect(
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                CONTROL_RADIUS,
                Some(fill),
                None,
            );
        } else if let Some(hover_fill) = fill {
            d.rrect(
                rect.l,
                rect.t,
                rect.w,
                rect.h,
                CONTROL_RADIUS,
                Some(hover_fill),
                None,
            );
        }
        let glyph = if hovered || pressed {
            palette::TEXT_PRIMARY
        } else {
            palette::TEXT_SECONDARY
        };
        let cx = rect.cx();
        let cy = rect.cy();
        d.icon_line(cx - 4.0, cy - 4.0, cx + 4.0, cy + 4.0, 1.5, glyph);
        d.icon_line(cx - 4.0, cy + 4.0, cx + 4.0, cy - 4.0, 1.5, glyph);
        return;
    }

    if let Some(fill_color) = fill {
        d.rrect(
            rect.l,
            rect.t,
            rect.w,
            rect.h,
            CONTROL_RADIUS,
            Some(fill_color),
            None,
        );
    }
    let glyph = if app.hover_button == id {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_SECONDARY
    };
    let cx = rect.cx();
    let cy = rect.cy();
    match id {
        ID_EXPAND_BUTTON => {
            if app.expanded {
                // Chevron up.
                d.icon_line(cx - 4.4, cy + 2.2, cx, cy - 2.2, 1.5, glyph);
                d.icon_line(cx, cy - 2.2, cx + 4.4, cy + 2.2, 1.5, glyph);
            } else {
                // Chevron down.
                d.icon_line(cx - 4.4, cy - 2.2, cx, cy + 2.2, 1.5, glyph);
                d.icon_line(cx, cy + 2.2, cx + 4.4, cy - 2.2, 1.5, glyph);
            }
        }
        ID_PREV_DRAFT_BUTTON | ID_PREV_CONFIRM_BUTTON => {
            d.icon_line(cx + 2.0, cy - 4.4, cx - 2.4, cy, 1.5, glyph);
            d.icon_line(cx - 2.4, cy, cx + 2.0, cy + 4.4, 1.5, glyph);
        }
        ID_NEXT_DRAFT_BUTTON | ID_NEXT_CONFIRM_BUTTON => {
            d.icon_line(cx - 2.0, cy - 4.4, cx + 2.4, cy, 1.5, glyph);
            d.icon_line(cx + 2.4, cy, cx - 2.0, cy + 4.4, 1.5, glyph);
        }
        _ => {}
    }
}

fn active_card_requires_ack(app: &App) -> bool {
    app.preview_key
        .as_deref()
        .and_then(|key| app.customers.iter().find(|card| card.session_key == key))
        .is_some_and(|card| card.requires_ack)
}

fn copy_confirmation_needed(app: &App, draft: &str) -> bool {
    draft_requires_copy_confirmation(
        draft,
        &app.last_confirmations,
        active_card_requires_ack(app),
    )
}

fn is_copy_armed(app: &App) -> bool {
    let current_draft = unsafe { get_control_text(app.draft) };
    let key = (app.active_push_id.clone(), current_draft.clone());
    app.copy_armed_key.as_ref() == Some(&key) && copy_confirmation_needed(app, &current_draft)
}

fn icon_button_fill(app: &App, id: isize, idle: Rgba) -> Option<Rgba> {
    if app.pressed_button == id {
        return Some(palette::CONTROL_PRESSED);
    }
    if app.hover_button == id {
        let hover = palette::CONTROL_HOVER;
        let t = app.hover_motion.value();
        if t <= 0.001 {
            return None;
        }
        return Some(mix_rgba(idle.with_alpha_mul(0.0), hover, t));
    }
    None
}

fn button_rect(id: isize, app: &App) -> Option<LRect> {
    match id {
        ID_COPY_BUTTON => Some(copy_rect()),
        ID_DISMISS_BUTTON => Some(dismiss_rect()),
        ID_CLOSE_BUTTON => Some(close_rect()),
        ID_EXPAND_BUTTON => Some(expand_rect()),
        ID_PREV_DRAFT_BUTTON if app.has_versions => Some(prev_draft_rect()),
        ID_NEXT_DRAFT_BUTTON if app.has_versions => Some(next_draft_rect()),
        ID_PREV_CONFIRM_BUTTON if app.last_confirmations.len() > 1 => Some(prev_confirm_rect()),
        ID_NEXT_CONFIRM_BUTTON if app.last_confirmations.len() > 1 => Some(next_confirm_rect()),
        id if id >= ID_ROW_BASE && id < ID_ROW_BASE + CUSTOMER_ROWS as isize => {
            if !app.expanded {
                return None;
            }
            let index = (id - ID_ROW_BASE) as usize;
            if index >= app.customers.len().min(CUSTOMER_ROWS) {
                return None;
            }
            Some(row_rect(index))
        }
        _ => None,
    }
}

fn button_at(point: POINT, app: &App) -> Option<isize> {
    for id in [
        ID_COPY_BUTTON,
        ID_DISMISS_BUTTON,
        ID_CLOSE_BUTTON,
        ID_EXPAND_BUTTON,
        ID_PREV_DRAFT_BUTTON,
        ID_NEXT_DRAFT_BUTTON,
        ID_PREV_CONFIRM_BUTTON,
        ID_NEXT_CONFIRM_BUTTON,
    ] {
        if button_rect(id, app).is_some_and(|rect| rect.contains(point)) {
            return Some(id);
        }
    }
    if app.expanded {
        for index in 0..CUSTOMER_ROWS.min(app.customers.len()) {
            let id = ID_ROW_BASE + index as isize;
            if row_rect(index).contains(point) {
                return Some(id);
            }
        }
    }
    None
}

unsafe fn handle_action(app: &mut App, hwnd: HWND, id: isize) {
    match id {
        ID_COPY_BUTTON => {
            let draft = get_control_text(app.draft);
            if draft.trim().is_empty() {
                return;
            }
            let key = (app.active_push_id.clone(), draft.clone());
            let needs_ack = copy_confirmation_needed(app, &draft);
            let already_armed = app.copy_armed_key.as_ref() == Some(&key);
            if matches!(
                copy_gate(needs_ack, already_armed),
                CopyGate::RequireConfirm
            ) {
                // First click on a risky / placeholder draft arms confirmation
                // only; clipboard and backend copy action are untouched.
                app.copy_armed_key = Some(key);
                app.notice_text = None;
                app.notice_until = None;
                start_anim(app, hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                return;
            }
            app.copy_armed_key = None;
            let copied = copy_to_clipboard(hwnd, &draft);
            if copied {
                app.notice_text = Some("已复制".to_string());
                app.notice_until = Some(Instant::now() + Duration::from_millis(1600));
            }
            if let Ok(mut state) = app.state.lock() {
                state.pending_action = Some(OverlayAction {
                    action: "copy".to_string(),
                    push_id: app.active_push_id.clone(),
                });
            }
            refresh_state(app, hwnd);
            tick_notice(app, hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ID_DISMISS_BUTTON => {
            if let Ok(mut state) = app.state.lock() {
                state.pending_action = Some(OverlayAction {
                    action: "dismiss".to_string(),
                    push_id: app.active_push_id.clone(),
                });
                if let Some(preview_key) = app.preview_key.as_deref() {
                    if let Some(card) = state
                        .customers
                        .iter_mut()
                        .find(|card| card.session_key == preview_key)
                    {
                        card.draft.clear();
                    }
                } else {
                    state.draft.clear();
                    state.reply_drafts.clear();
                    state.draft_index = 0;
                }
            }
            set_control_text(app.draft, "");
            app.last_draft.clear();
            refresh_state(app, hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ID_NEXT_DRAFT_BUTTON | ID_PREV_DRAFT_BUTTON => {
            if app.preview_key.is_some() || !app.has_versions {
                return;
            }
            let next = {
                let mut state = app.state.lock().expect("overlay mutex poisoned");
                if state.reply_drafts.len() > 1 {
                    Some(if id == ID_NEXT_DRAFT_BUTTON {
                        state.next_draft().to_string()
                    } else {
                        state.prev_draft().to_string()
                    })
                } else {
                    None
                }
            };
            if let Some(text) = next {
                set_control_text(app.draft, &text);
                app.last_draft = text;
                refresh_state(app, hwnd);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ID_PREV_CONFIRM_BUTTON | ID_NEXT_CONFIRM_BUTTON => {
            let delta = if id == ID_NEXT_CONFIRM_BUTTON { 1 } else { -1 };
            app.confirmation_index = cycle_confirmation_index(
                app.confirmation_index,
                app.last_confirmations.len(),
                delta,
            );
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ID_EXPAND_BUTTON => {
            app.expanded = !app.expanded;
            let now = Instant::now();
            app.expand_motion.set_target(
                if app.expanded { 1.0 } else { 0.0 },
                DURATION_NORMAL_MS,
                if app.expanded {
                    Easing::Enter
                } else {
                    Easing::Exit
                },
                now,
            );
            if !app.expanded && app.hover_button >= ID_ROW_BASE {
                app.hover_button = 0;
            }
            start_anim(app, hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ID_CLOSE_BUTTON => {
            let _ = DestroyWindow(hwnd);
        }
        id if id >= ID_ROW_BASE && id < ID_ROW_BASE + CUSTOMER_ROWS as isize => {
            let index = (id - ID_ROW_BASE) as usize;
            let key = app
                .customers
                .get(index)
                .map(|card| card.session_key.clone());
            if let Some(key) = key {
                if let Ok(mut state) = app.state.lock() {
                    let is_focused = state.focused_session_key.as_deref() == Some(key.as_str());
                    let is_selected_preview =
                        state.preview_session_key.as_deref() == Some(key.as_str());
                    state.preview_session_key = if is_focused || is_selected_preview {
                        None
                    } else {
                        Some(key)
                    };
                }
                refresh_state(app, hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        _ => {}
    }
}

fn point_from_lparam(lparam: LPARAM) -> POINT {
    let value = lparam.0 as i32;
    POINT {
        x: (value & 0xffff) as u16 as i16 as i32,
        y: ((value >> 16) & 0xffff) as u16 as i16 as i32,
    }
}

fn status_dot_color(status: &str, requires_ack: bool) -> Rgba {
    if requires_ack || status == "需人工确认" || status == "复制失败" {
        palette::CAUTION
    } else if status == "待回复" || status == "已复制" {
        palette::SUCCESS
    } else if status.starts_with("等待") {
        palette::TEXT_TERTIARY
    } else {
        palette::ACCENT
    }
}

unsafe fn set_control_text(control: HWND, text: &str) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let _ = SetWindowTextW(control, PCWSTR(wide.as_ptr()));
}

unsafe fn get_control_text(control: HWND) -> String {
    let length = GetWindowTextLengthW(control);
    if length <= 0 {
        return String::new();
    }
    let mut buffer = vec![0_u16; length as usize + 1];
    let copied = GetWindowTextW(control, &mut buffer);
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..copied as usize])
}

fn cached_brush(slot: &AtomicIsize, color: Rgba) -> HBRUSH {
    let cached = slot.load(Ordering::Acquire);
    if cached != 0 {
        return HBRUSH(cached as *mut core::ffi::c_void);
    }
    let brush = unsafe { CreateSolidBrush(gdi_color(color)) };
    slot.store(brush.0 as isize, Ordering::Release);
    brush
}

fn background_brush() -> HBRUSH {
    cached_brush(&BACKGROUND_BRUSH, palette::BACKGROUND)
}

fn copy_to_clipboard(owner: HWND, text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return false;
        }
        let copied = (|| {
            EmptyClipboard().ok()?;
            let handle = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).ok()?;
            let target = GlobalLock(handle);
            if target.is_null() {
                return None;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), target as *mut u16, wide.len());
            let _ = GlobalUnlock(handle);
            SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(handle.0))).ok()?;
            Some(())
        })();
        let _ = CloseClipboard();
        copied.is_some()
    }
}
