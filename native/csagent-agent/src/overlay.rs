//! Lightweight customer-facing overlay shell.
//!
//! The window intentionally shows only what an operator needs while chatting:
//! the buyer's latest request, a reply draft, and copy/dismiss actions. Backend
//! diagnostics stay in logs and the local HTTP API.

#[cfg(windows)]
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

#[cfg(windows)]
static OVERLAY_WINDOW: AtomicIsize = AtomicIsize::new(0);

/// Ask the native overlay thread to refresh immediately after a focus/push change.
#[cfg(windows)]
pub(crate) fn request_refresh() {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

    let hwnd = OVERLAY_WINDOW.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut core::ffi::c_void)),
                WM_APP + 1,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn request_refresh() {}

/// User-facing presentation state.
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct OverlayState {
    /// Short operator-facing state, such as `待回复` or `已复制`.
    pub status: String,
    /// Latest buyer request, trimmed for display.
    pub customer_text: String,
    /// Reply draft offered for copy/editing.
    pub draft: String,
    /// Temporary feedback expiry, such as copy confirmation.
    pub notice_until: Option<Instant>,
    /// Presentation diagnostics: when a focus/push asked for a repaint.
    pub refresh_requested_at: Option<SystemTime>,
    /// Presentation diagnostics: when the native window handled the repaint.
    pub refresh_handled_at: Option<SystemTime>,
}

/// Apply the newest backend push without exposing protocol/session internals.
pub fn apply_push(
    state: &mut OverlayState,
    push: Option<&serde_json::Value>,
    latest_customer_text: &str,
) {
    if !latest_customer_text.trim().is_empty() {
        state.customer_text = latest_customer_text.trim().to_string();
    }

    let draft = push
        .and_then(|push| push.get("decision"))
        .and_then(|decision| decision.get("reply_draft"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();

    state.notice_until = None;
    state.refresh_requested_at = Some(SystemTime::now());
    if !draft.is_empty() {
        state.draft = draft.to_string();
        state.status = "待回复".to_string();
    } else if state.draft.trim().is_empty() {
        state.status = "等待买家消息".to_string();
    } else {
        state.status = "待回复".to_string();
    }

    if state.customer_text.trim().is_empty() {
        state.customer_text = "新的买家消息".to_string();
    }

    request_refresh();
}

/// Run the overlay until the user closes it.
pub fn run(state: Arc<Mutex<OverlayState>>) -> Result<(), String> {
    #[cfg(windows)]
    {
        native::run(state).map_err(|error| error.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = state;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shows_buyer_request_and_draft_without_protocol_fields() {
        let mut state = OverlayState::default();
        let push = json!({
            "session_key": "v1/taobao/shop/account/chat",
            "decision": {"reply_draft": "您好，这边帮您跟进。"}
        });

        apply_push(&mut state, Some(&push), "付款失败了");

        assert_eq!(state.customer_text, "付款失败了");
        assert_eq!(state.draft, "您好，这边帮您跟进。");
        assert_eq!(state.status, "待回复");
    }

    #[test]
    fn new_push_resets_stale_copy_feedback() {
        let mut state = OverlayState {
            status: "已复制".to_string(),
            customer_text: "付款失败了".to_string(),
            draft: "旧草稿".to_string(),
            notice_until: Some(Instant::now() + std::time::Duration::from_secs(30)),
            ..OverlayState::default()
        };
        let push = json!({"decision": {"reply_draft": "新草稿"}});

        apply_push(&mut state, Some(&push), "付款失败了");

        assert_eq!(state.status, "待回复");
        assert!(state.notice_until.is_none());
    }

    #[test]
    fn keeps_waiting_state_without_a_draft() {
        let mut state = OverlayState::default();

        apply_push(&mut state, None, "");

        assert_eq!(state.status, "等待买家消息");
        assert!(state.draft.is_empty());
    }
}

#[cfg(windows)]
mod native {
    use super::OVERLAY_WINDOW;
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;

    use windows::core::{w, Result, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
        CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect,
        InvalidateRect, MonitorFromPoint, RoundRect, ScreenToClient, SelectObject, SetBkColor,
        SetBkMode, SetTextColor, UpdateWindow, CLEARTYPE_QUALITY, DRAW_TEXT_FORMAT, DT_CENTER,
        DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD,
        HBRUSH, HDC, HFONT, HGDIOBJ, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, SRCCOPY,
        TRANSPARENT,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::UI::HiDpi::{
        GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, IsWindow,
        KillTimer, LoadCursorW, LoadImageW, PostQuitMessage, RegisterClassW, SendMessageW,
        SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
        CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, ES_AUTOVSCROLL, ES_MULTILINE, ES_WANTRETURN,
        GWLP_USERDATA, HICON, HTCAPTION, HTCLIENT, IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE, MSG,
        SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOZORDER, SW_SHOWDEFAULT, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_COMMAND, WM_CREATE, WM_CTLCOLOREDIT, WM_DESTROY, WM_ERASEBKGND,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE, WM_NCHITTEST, WM_PAINT,
        WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        WS_TABSTOP, WS_VISIBLE,
    };

    use super::OverlayState;

    const TIMER_NOTICE: usize = 1;
    const WM_APP_REFRESH: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
    const ID_COPY_BUTTON: isize = 2001;
    const ID_DISMISS_BUTTON: isize = 2002;
    const ID_CLOSE_BUTTON: isize = 2003;
    const WINDOW_WIDTH: i32 = 420;
    const WINDOW_HEIGHT: i32 = 252;

    static BACKGROUND_BRUSH: AtomicIsize = AtomicIsize::new(0);
    static FIELD_BRUSH: AtomicIsize = AtomicIsize::new(0);
    static APP_DPI: AtomicU32 = AtomicU32::new(96);

    /// Scale a logical 96-DPI layout value to the active display density.
    fn dp(value: i32) -> i32 {
        let dpi = APP_DPI.load(Ordering::Acquire).max(96) as f64;
        ((value as f64 * dpi / 96.0).round() as i32).max(1)
    }

    /// Reduce scheduler delay when a focus watcher posts a refresh.
    fn set_current_thread_priority_highest() {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };

        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
    }

    /// Opt into per-monitor DPI before creating any window or GDI object.
    ///
    /// Without this, Windows bitmap-stretches the fixed-pixel overlay after a
    /// resolution/scaling change, which is the reported blur.
    fn enable_per_monitor_dpi() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

            // GetDpiForSystem can still report the 96-DPI system value on a
            // high-DPI RDP monitor. Query the effective DPI of the monitor
            // where the overlay will appear, before any window is created.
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

    const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
        COLORREF((blue as u32) << 16 | (green as u32) << 8 | red as u32)
    }

    // Dark neutral base with one restrained accent for primary actions.
    mod palette {
        use super::rgb;

        pub const BACKGROUND: windows::Win32::Foundation::COLORREF = rgb(16, 19, 24);
        pub const SURFACE: windows::Win32::Foundation::COLORREF = rgb(23, 27, 34);
        pub const FIELD: windows::Win32::Foundation::COLORREF = rgb(16, 20, 26);
        pub const BORDER: windows::Win32::Foundation::COLORREF = rgb(43, 50, 61);
        pub const BORDER_STRONG: windows::Win32::Foundation::COLORREF = rgb(59, 71, 87);
        pub const TEXT: windows::Win32::Foundation::COLORREF = rgb(243, 245, 247);
        pub const MUTED: windows::Win32::Foundation::COLORREF = rgb(162, 172, 185);
        pub const SUBTLE: windows::Win32::Foundation::COLORREF = rgb(114, 125, 140);
        pub const ACCENT: windows::Win32::Foundation::COLORREF = rgb(249, 115, 22);
        pub const ACCENT_HOVER: windows::Win32::Foundation::COLORREF = rgb(251, 146, 60);
        pub const ACCENT_PRESSED: windows::Win32::Foundation::COLORREF = rgb(194, 65, 12);
        pub const SUCCESS: windows::Win32::Foundation::COLORREF = rgb(34, 197, 94);
        pub const DANGER: windows::Win32::Foundation::COLORREF = rgb(239, 68, 68);
        pub const BUTTON_NEUTRAL: windows::Win32::Foundation::COLORREF = rgb(31, 41, 55);
        pub const BUTTON_NEUTRAL_HOVER: windows::Win32::Foundation::COLORREF = rgb(39, 48, 61);
        pub const BUTTON_NEUTRAL_PRESSED: windows::Win32::Foundation::COLORREF = rgb(26, 33, 43);
        pub const FOCUS: windows::Win32::Foundation::COLORREF = rgb(96, 165, 250);
        pub const BUYER_BG: windows::Win32::Foundation::COLORREF = rgb(23, 42, 61);
        pub const BUYER_BORDER: windows::Win32::Foundation::COLORREF = rgb(59, 130, 246);
        pub const BUYER_TEXT: windows::Win32::Foundation::COLORREF = rgb(147, 197, 253);
        pub const SUGGESTION_BG: windows::Win32::Foundation::COLORREF = rgb(59, 34, 18);
        pub const SUGGESTION_BORDER: windows::Win32::Foundation::COLORREF = rgb(249, 115, 22);
        pub const SUGGESTION_TEXT: windows::Win32::Foundation::COLORREF = rgb(253, 186, 116);
    }

    struct App {
        state: Arc<Mutex<OverlayState>>,
        draft: HWND,
        title_font: HFONT,
        body_font: HFONT,
        label_font: HFONT,
        button_font: HFONT,
        last_customer: String,
        last_draft: String,
        last_status: String,
        hover_button: isize,
        pressed_button: isize,
    }

    pub fn run(state: Arc<Mutex<OverlayState>>) -> Result<()> {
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
                hInstance: instance.into(),
                hIcon: LoadImageW(
                    Some(instance.into()),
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

            let app = Box::new(App {
                state,
                draft: HWND::default(),
                title_font: HFONT::default(),
                body_font: HFONT::default(),
                label_font: HFONT::default(),
                button_font: HFONT::default(),
                last_customer: String::new(),
                last_draft: String::new(),
                last_status: String::new(),
                hover_button: 0,
                pressed_button: 0,
            });
            let app_pointer = Box::into_raw(app);

            let screen_width = GetSystemMetrics(SM_CXSCREEN);
            let screen_height = GetSystemMetrics(SM_CYSCREEN);
            let window_width = dp(WINDOW_WIDTH);
            let window_height = dp(WINDOW_HEIGHT);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class_name,
                w!("AI 客服助手"),
                WS_POPUP | WS_VISIBLE,
                screen_width - window_width - dp(28),
                screen_height - window_height - dp(40),
                window_width,
                window_height,
                None,
                None,
                Some(instance),
                Some(app_pointer as *const core::ffi::c_void),
            )?;
            OVERLAY_WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
            // Some RDP drivers report 96 DPI for a just-created window and
            // only settle on the effective value after activation. Preserve
            // the larger monitor DPI used to create the fonts/layout.
            let window_dpi = GetDpiForWindow(hwnd).max(96);
            let current_dpi = APP_DPI.load(Ordering::Acquire).max(96);
            APP_DPI.store(current_dpi.max(window_dpi), Ordering::Release);

            // Windows 11 rounds popup windows when asked; older systems ignore this.
            let corner_preference = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner_preference as *const _ as *const core::ffi::c_void,
                std::mem::size_of_val(&corner_preference) as u32,
            );

            let _ = ShowWindow(hwnd, SW_SHOWDEFAULT);
            let _ = UpdateWindow(hwnd);

            // Reassert the final DPI-scaled frame after the window is shown;
            // some RDP sessions reset the initial placement during show.
            let _ = SetWindowPos(
                hwnd,
                None,
                screen_width - window_width - dp(28),
                screen_height - window_height - dp(40),
                window_width,
                window_height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );

            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }

            let _ = Box::from_raw(app_pointer);
            Ok(())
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

        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        if pointer == 0 {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let app = &mut *(pointer as *mut App);

        match message {
            WM_NCHITTEST => {
                let mut point = point_from_lparam(lparam);
                let _ = ScreenToClient(hwnd, &mut point);
                if button_at(point).is_some() || point_in_rect(point, &edit_field_rect()) {
                    LRESULT(HTCLIENT as isize)
                } else {
                    LRESULT(HTCAPTION as isize)
                }
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_CTLCOLOREDIT => {
                let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
                SetTextColor(hdc, palette::TEXT);
                SetBkColor(hdc, palette::FIELD);
                LRESULT(field_brush().0 as isize)
            }
            WM_PAINT => {
                paint_window(hwnd, app);
                LRESULT(0)
            }
            WM_CREATE => {
                create_components(app, hwnd);
                refresh_state(app, hwnd);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 as usize == TIMER_NOTICE => {
                let _ = KillTimer(Some(hwnd), TIMER_NOTICE);
                refresh_state(app, hwnd);
                LRESULT(0)
            }
            WM_APP_REFRESH => {
                refresh_state(app, hwnd);
                if let Ok(mut state) = app.state.lock() {
                    state.refresh_handled_at = Some(SystemTime::now());
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let hover = button_at(point_from_lparam(lparam)).unwrap_or(0);
                if hover != app.hover_button {
                    app.hover_button = hover;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let point = point_from_lparam(lparam);
                if let Some(button) = button_at(point) {
                    app.pressed_button = button;
                    SetCapture(hwnd);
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
                    if button_at(point) == Some(pressed) {
                        handle_action(app, hwnd, pressed);
                    }
                    if IsWindow(Some(hwnd)).as_bool() {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let command = (wparam.0 & 0xffff) as isize;
                if command == ID_COPY_BUTTON || command == ID_DISMISS_BUTTON {
                    handle_action(app, hwnd, command);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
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
        app.title_font = create_font(dp(18), FW_SEMIBOLD.0 as i32);
        app.body_font = create_font(dp(15), FW_NORMAL.0 as i32);
        app.label_font = create_font(dp(12), FW_NORMAL.0 as i32);
        app.button_font = create_font(dp(14), FW_SEMIBOLD.0 as i32);

        let edit_rect = edit_control_rect();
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
            edit_rect.left,
            edit_rect.top,
            edit_rect.right - edit_rect.left,
            edit_rect.bottom - edit_rect.top,
            Some(hwnd),
            None,
            Some(instance),
            None,
        )
        .unwrap_or_default();
        SendMessageW(
            app.draft,
            WM_SETFONT,
            Some(WPARAM(app.body_font.0 as usize)),
            Some(LPARAM(1)),
        );
    }

    unsafe fn refresh_state(app: &mut App, hwnd: HWND) -> bool {
        let mut changed = false;
        let (customer, draft, status) = {
            let mut state = app.state.lock().expect("overlay mutex poisoned");
            if let Some(expiry) = state.notice_until {
                if std::time::Instant::now() >= expiry {
                    state.notice_until = None;
                    state.status.clear();
                }
            }
            let status = if state.status.is_empty() {
                if state.draft.trim().is_empty() {
                    "等待买家消息".to_string()
                } else {
                    "待回复".to_string()
                }
            } else {
                state.status.clone()
            };
            (state.customer_text.clone(), state.draft.clone(), status)
        };

        if customer != app.last_customer {
            app.last_customer = customer;
            changed = true;
        }
        if draft != app.last_draft {
            set_control_text(app.draft, &draft);
            app.last_draft = draft;
            changed = true;
        }
        if status != app.last_status {
            app.last_status = status;
            changed = true;
        }

        if changed {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        schedule_notice_expiry(app, hwnd);
        changed
    }

    /// Keep the UI idle unless a temporary notice actually needs to disappear.
    unsafe fn schedule_notice_expiry(app: &mut App, hwnd: HWND) {
        let due_ms = app
            .state
            .lock()
            .ok()
            .and_then(|state| state.notice_until)
            .and_then(|expiry| expiry.checked_duration_since(std::time::Instant::now()))
            .map(|remaining| remaining.as_millis().max(1) as usize);

        match due_ms {
            Some(delay_ms) => {
                SetTimer(Some(hwnd), TIMER_NOTICE, delay_ms as u32, None);
            }
            None => {
                let _ = KillTimer(Some(hwnd), TIMER_NOTICE);
            }
        }
    }

    unsafe fn paint_window(hwnd: HWND, app: &App) {
        let mut paint = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut paint);
        let client = RECT {
            left: 0,
            top: 0,
            right: dp(WINDOW_WIDTH),
            bottom: dp(WINDOW_HEIGHT),
        };
        let memory_dc = CreateCompatibleDC(Some(hdc));
        let memory_bitmap = CreateCompatibleBitmap(hdc, dp(WINDOW_WIDTH), dp(WINDOW_HEIGHT));
        let old_bitmap = SelectObject(memory_dc, HGDIOBJ::from(memory_bitmap));

        FillRect(memory_dc, &client, background_brush());
        draw_header(memory_dc, app);
        draw_buyer_panel(memory_dc, app);
        draw_suggestion_panel(memory_dc, app);
        draw_actions(memory_dc, app);

        let _ = BitBlt(
            hdc,
            0,
            0,
            dp(WINDOW_WIDTH),
            dp(WINDOW_HEIGHT),
            Some(memory_dc),
            0,
            0,
            SRCCOPY,
        );

        SelectObject(memory_dc, old_bitmap);
        let _ = DeleteObject(HGDIOBJ::from(memory_bitmap));
        let _ = DeleteDC(memory_dc);
        let _ = EndPaint(hwnd, &paint);
    }

    unsafe fn draw_header(hdc: HDC, app: &App) {
        let brand_rect = rect(16, 14, 26, 26);
        draw_round_rect(hdc, &brand_rect, palette::ACCENT, None, 8);
        draw_text(
            hdc,
            "AI",
            brand_rect,
            app.button_font,
            palette::TEXT,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        draw_text(
            hdc,
            "AI 客服助手",
            rect(50, 16, 170, 22),
            app.title_font,
            palette::TEXT,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        let pill_rect = rect(244, 15, 124, 24);
        let status = if app.last_status.is_empty() {
            "等待买家消息"
        } else {
            app.last_status.as_str()
        };
        draw_round_rect(hdc, &pill_rect, palette::SURFACE, Some(palette::BORDER), 12);
        let dot = rect(258, 23, 8, 8);
        draw_circle(hdc, &dot, status_color(status));
        draw_text(
            hdc,
            status,
            rect(272, 15, 90, 24),
            app.label_font,
            palette::TEXT,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        draw_button(hdc, app, ID_CLOSE_BUTTON);
    }

    unsafe fn draw_buyer_panel(hdc: HDC, app: &App) {
        let panel = rect(16, 54, 388, 44);
        draw_round_rect(hdc, &panel, palette::SURFACE, Some(palette::BORDER), 12);
        draw_vertical_label(
            hdc,
            "买",
            rect(26, 64, 24, 24),
            app.label_font,
            palette::BUYER_BG,
            palette::BUYER_BORDER,
            palette::BUYER_TEXT,
        );
        draw_text(
            hdc,
            &app.last_customer,
            rect(62, 64, 318, 24),
            app.body_font,
            palette::TEXT,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    unsafe fn draw_suggestion_panel(hdc: HDC, app: &App) {
        let panel = rect(16, 106, 388, 90);
        draw_round_rect(hdc, &panel, palette::SURFACE, Some(palette::BORDER), 12);
        draw_vertical_label(
            hdc,
            "建议回复",
            rect(26, 116, 24, 70),
            app.label_font,
            palette::SUGGESTION_BG,
            palette::SUGGESTION_BORDER,
            palette::SUGGESTION_TEXT,
        );

        let focused = GetFocus() == app.draft;
        let border = if focused {
            palette::FOCUS
        } else {
            palette::BORDER
        };
        draw_round_rect(hdc, &edit_field_rect(), palette::FIELD, Some(border), 10);
    }

    unsafe fn draw_actions(hdc: HDC, app: &App) {
        draw_button(hdc, app, ID_COPY_BUTTON);
        draw_button(hdc, app, ID_DISMISS_BUTTON);
    }

    unsafe fn draw_button(hdc: HDC, app: &App, id: isize) {
        let item_rect = button_rect(id);
        let hovered = app.hover_button == id;
        let pressed = app.pressed_button == id;

        let (fill, border, text_color) = if id == ID_COPY_BUTTON {
            if pressed {
                (
                    palette::ACCENT_PRESSED,
                    palette::ACCENT_PRESSED,
                    palette::TEXT,
                )
            } else if hovered {
                (palette::ACCENT_HOVER, palette::ACCENT_HOVER, palette::TEXT)
            } else {
                (palette::ACCENT, palette::ACCENT, palette::TEXT)
            }
        } else if id == ID_CLOSE_BUTTON {
            if pressed {
                (
                    palette::BUTTON_NEUTRAL_PRESSED,
                    palette::BORDER,
                    palette::TEXT,
                )
            } else if hovered {
                (
                    palette::BUTTON_NEUTRAL_HOVER,
                    palette::BORDER_STRONG,
                    palette::TEXT,
                )
            } else {
                (palette::BACKGROUND, palette::BACKGROUND, palette::MUTED)
            }
        } else if pressed {
            (
                palette::BUTTON_NEUTRAL_PRESSED,
                palette::BORDER_STRONG,
                palette::TEXT,
            )
        } else if hovered {
            (
                palette::BUTTON_NEUTRAL_HOVER,
                palette::BORDER_STRONG,
                palette::TEXT,
            )
        } else {
            (palette::BUTTON_NEUTRAL, palette::BORDER, palette::TEXT)
        };

        let radius = if id == ID_CLOSE_BUTTON { 8 } else { 10 };
        draw_round_rect(hdc, &item_rect, fill, Some(border), radius);
        let text = match id {
            ID_COPY_BUTTON => "复制",
            ID_CLOSE_BUTTON => "×",
            _ => "忽略",
        };
        draw_text(
            hdc,
            text,
            item_rect,
            app.button_font,
            text_color,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }

    unsafe fn handle_action(app: &mut App, hwnd: HWND, id: isize) {
        match id {
            ID_COPY_BUTTON => {
                let draft = get_control_text(app.draft);
                let copied = copy_to_clipboard(hwnd, &draft);
                {
                    let mut state = app.state.lock().expect("overlay mutex poisoned");
                    state.status = if copied {
                        "已复制".to_string()
                    } else {
                        "复制失败".to_string()
                    };
                    state.notice_until =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                }
                refresh_state(app, hwnd);
            }
            ID_DISMISS_BUTTON => {
                {
                    let mut state = app.state.lock().expect("overlay mutex poisoned");
                    state.draft.clear();
                    state.status = "已忽略".to_string();
                    state.notice_until =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                }
                refresh_state(app, hwnd);
            }
            ID_CLOSE_BUTTON => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        }
    }

    fn button_rect(id: isize) -> RECT {
        match id {
            ID_COPY_BUTTON => rect(16, 208, 116, 30),
            ID_DISMISS_BUTTON => rect(140, 208, 116, 30),
            ID_CLOSE_BUTTON => rect(378, 15, 26, 24),
            _ => rect(0, 0, 0, 0),
        }
    }

    fn edit_field_rect() -> RECT {
        rect(62, 116, 318, 70)
    }

    fn edit_control_rect() -> RECT {
        rect(66, 120, 310, 62)
    }

    fn button_at(point: POINT) -> Option<isize> {
        for id in [ID_COPY_BUTTON, ID_DISMISS_BUTTON, ID_CLOSE_BUTTON] {
            if point_in_rect(point, &button_rect(id)) {
                return Some(id);
            }
        }
        None
    }

    fn point_in_rect(point: POINT, rect: &RECT) -> bool {
        point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
    }

    fn point_from_lparam(lparam: LPARAM) -> POINT {
        let value = lparam.0 as i32;
        POINT {
            x: (value & 0xffff) as u16 as i16 as i32,
            y: ((value >> 16) & 0xffff) as u16 as i16 as i32,
        }
    }

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        let left = dp(left);
        let top = dp(top);
        RECT {
            left,
            top,
            right: left + dp(width),
            bottom: top + dp(height),
        }
    }

    fn status_color(status: &str) -> COLORREF {
        match status {
            "待回复" | "生成中" => palette::ACCENT,
            "已复制" => palette::SUCCESS,
            "复制失败" => palette::DANGER,
            _ => palette::SUBTLE,
        }
    }

    unsafe fn draw_round_rect(
        hdc: HDC,
        rect: &RECT,
        fill: COLORREF,
        border: Option<COLORREF>,
        radius: i32,
    ) {
        let border_color = border.unwrap_or(fill);
        let radius = dp(radius);
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, dp(1), border_color);
        let old_brush = SelectObject(hdc, HGDIOBJ::from(brush));
        let old_pen = SelectObject(hdc, HGDIOBJ::from(pen));

        let _ = RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius * 2,
            radius * 2,
        );

        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ::from(brush));
        let _ = DeleteObject(HGDIOBJ::from(pen));
    }

    unsafe fn draw_circle(hdc: HDC, rect: &RECT, color: COLORREF) {
        let brush = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, dp(1), color);
        let old_brush = SelectObject(hdc, HGDIOBJ::from(brush));
        let old_pen = SelectObject(hdc, HGDIOBJ::from(pen));

        let _ = Ellipse(hdc, rect.left, rect.top, rect.right, rect.bottom);

        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ::from(brush));
        let _ = DeleteObject(HGDIOBJ::from(pen));
    }

    unsafe fn draw_vertical_label(
        hdc: HDC,
        text: &str,
        label_rect: RECT,
        font: HFONT,
        fill: COLORREF,
        border: COLORREF,
        color: COLORREF,
    ) {
        draw_round_rect(hdc, &label_rect, fill, Some(border), 8);
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            return;
        }

        // Keep the glyphs together in the middle instead of stretching them
        // across the full rail height.
        let slot_height = dp(18).min((label_rect.bottom - label_rect.top) / chars.len() as i32);
        let content_height = chars.len() as i32 * slot_height;
        let rail_height = label_rect.bottom - label_rect.top;
        let first_top = label_rect.top + (rail_height - content_height) / 2;

        for (index, character) in chars.iter().enumerate() {
            let slot_top = first_top + index as i32 * slot_height;
            // label_rect and slot_top are already physical pixels. Do not pass
            // them through rect() again, which would scale them a second time.
            let slot = RECT {
                left: label_rect.left + dp(1),
                top: slot_top,
                right: label_rect.right - dp(1),
                bottom: slot_top + slot_height,
            };
            draw_text(
                hdc,
                &character.to_string(),
                slot,
                font,
                color,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }

    unsafe fn draw_text(
        hdc: HDC,
        text: &str,
        rect: RECT,
        font: HFONT,
        color: COLORREF,
        format: DRAW_TEXT_FORMAT,
    ) {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        SetTextColor(hdc, color);
        SetBkMode(hdc, TRANSPARENT);
        let old_font = SelectObject(hdc, HGDIOBJ::from(font));
        let mut text_rect = rect;
        DrawTextW(hdc, &mut wide, &mut text_rect, format);
        SelectObject(hdc, old_font);
    }

    unsafe fn set_control_text(control: HWND, text: &str) {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let _ = SetWindowTextW(control, PCWSTR(wide.as_ptr()));
    }

    fn create_font(size: i32, weight: i32) -> HFONT {
        unsafe {
            CreateFontW(
                -size,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                windows::Win32::Graphics::Gdi::DEFAULT_CHARSET,
                windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
                windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Microsoft YaHei UI"),
            )
        }
    }

    fn cached_brush(slot: &AtomicIsize, color: COLORREF) -> HBRUSH {
        let cached = slot.load(Ordering::Acquire);
        if cached != 0 {
            return HBRUSH(cached as *mut core::ffi::c_void);
        }
        let brush = unsafe { CreateSolidBrush(color) };
        slot.store(brush.0 as isize, Ordering::Release);
        brush
    }

    fn background_brush() -> HBRUSH {
        cached_brush(&BACKGROUND_BRUSH, palette::BACKGROUND)
    }

    fn field_brush() -> HBRUSH {
        cached_brush(&FIELD_BRUSH, palette::FIELD)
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
}
