use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use image::imageops::FilterType;
use image::RgbaImage;
use windows_sys::Win32::Foundation::{FreeLibrary, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint,
    FillRect, GetDC, GetDeviceCaps, GetMonitorInfoW, GetStockObject, InvalidateRect, LineTo,
    MonitorFromPoint, MoveToEx, ReleaseDC, RoundRect, SelectObject, SetBkMode, SetDIBitsToDevice,
    SetTextColor, SetWindowRgn, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    FF_SWISS, FW_NORMAL, FW_SEMIBOLD, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, LOGPIXELSX,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, NULL_PEN, OUT_TT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, GetWindowRect, KillTimer, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, SystemParametersInfoW, TranslateMessage, CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, IDC_HAND, MA_NOACTIVATE, MSG, SPI_GETWORKAREA,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::overlay::{
    compute_top_right_origin, OverlayAction, OverlayCardModel, OverlayTone, ScreenRect,
};
use crate::platform::MainWindowWaker;

const WM_APP_UPDATE: u32 = WM_APP + 1;
const WM_APP_QUIT: u32 = WM_APP + 2;
const WM_MOUSELEAVE: u32 = 0x02A3;

const ANIM_TIMER_ID: usize = 1;
const ANIM_INTERVAL_MS: u32 = 45;

const CARD_LOGICAL_WIDTH: i32 = 364;
const CARD_LOGICAL_HEIGHT: i32 = 214;
const CARD_LOGICAL_INSET: i32 = 16;
const CARD_LOGICAL_RADIUS_WIN10: i32 = 24;
const CARD_LOGICAL_RADIUS_WIN11: i32 = 16;

const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWCP_ROUND: u32 = 2;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    None,
    Close,
    Cancel,
}

#[derive(Clone, Copy)]
struct CardRects {
    close: RECT,
    cancel: Option<RECT>,
}

struct Palette {
    bg: u32,
    border: u32,
    divider: u32,
    text_primary: u32,
    text_secondary: u32,
    track_bg: u32,
    badge_bg: u32,
    badge_fg: u32,
    close_fg: u32,
    close_hover_bg: u32,
    btn_bg: u32,
    btn_hover_bg: u32,
    btn_pressed_bg: u32,
    btn_border: u32,
    btn_disabled_fg: u32,
    accent: u32,
}

impl Palette {
    fn from_model(model: &OverlayCardModel) -> Self {
        let accent = match model.tone {
            OverlayTone::Active => rgb(59, 130, 246),
            OverlayTone::Success => rgb(34, 197, 94),
            OverlayTone::Error => rgb(239, 68, 68),
            OverlayTone::Muted => rgb(148, 163, 184),
        };
        if model.dark_mode {
            Self {
                bg: rgb(30, 34, 42),
                border: rgb(58, 66, 82),
                divider: rgb(47, 53, 66),
                text_primary: rgb(243, 244, 246),
                text_secondary: rgb(156, 163, 175),
                track_bg: rgb(49, 56, 70),
                badge_bg: rgb(52, 62, 80),
                badge_fg: rgb(191, 219, 254),
                close_fg: rgb(180, 188, 200),
                close_hover_bg: rgb(55, 63, 78),
                btn_bg: rgb(44, 50, 63),
                btn_hover_bg: rgb(57, 65, 82),
                btn_pressed_bg: rgb(68, 77, 96),
                btn_border: rgb(75, 85, 102),
                btn_disabled_fg: rgb(112, 120, 134),
                accent,
            }
        } else {
            Self {
                bg: rgb(255, 255, 255),
                border: rgb(216, 224, 236),
                divider: rgb(234, 239, 246),
                text_primary: rgb(17, 24, 39),
                text_secondary: rgb(100, 116, 139),
                track_bg: rgb(226, 232, 240),
                badge_bg: rgb(239, 246, 255),
                badge_fg: rgb(37, 99, 235),
                close_fg: rgb(100, 116, 139),
                close_hover_bg: rgb(241, 245, 249),
                btn_bg: rgb(248, 250, 252),
                btn_hover_bg: rgb(241, 245, 249),
                btn_pressed_bg: rgb(226, 232, 240),
                btn_border: rgb(203, 213, 225),
                btn_disabled_fg: rgb(148, 163, 184),
                accent,
            }
        }
    }
}

struct CachedIcon {
    size: i32,
    bg_color: u32,
    bgra: Vec<u8>,
}

struct OverlayWindowData {
    shared: Arc<Mutex<OverlayCardModel>>,
    action_tx: mpsc::Sender<OverlayAction>,
    waker: MainWindowWaker,
    model: OverlayCardModel,
    visible: bool,
    dwm_rounded: bool,
    last_region_size: (i32, i32),
    timer_running: bool,
    anim_tick: u32,
    hover: HitTarget,
    pressed: HitTarget,
    tracking_mouse: bool,
    dragging: bool,
    drag_start_cursor: POINT,
    drag_start_win: POINT,
    rects: CardRects,
    source_icon: Option<RgbaImage>,
    cached_icon: Option<CachedIcon>,
}

impl OverlayWindowData {
    fn ensure_icon_bitmap(&mut self, size: i32, bg_color: u32) -> Option<&[u8]> {
        if size <= 0 {
            return None;
        }
        let needs_rebuild = match &self.cached_icon {
            Some(c) => c.size != size || c.bg_color != bg_color,
            None => true,
        };
        if needs_rebuild {
            let src = self.source_icon.as_ref()?;
            let resized =
                image::imageops::resize(src, size as u32, size as u32, FilterType::Lanczos3);
            let bg_r = bg_color & 0xFF;
            let bg_g = (bg_color >> 8) & 0xFF;
            let bg_b = (bg_color >> 16) & 0xFF;
            let mut bgra = Vec::with_capacity((size * size * 4) as usize);
            for p in resized.pixels() {
                let a = u32::from(p[3]);
                let inv = 255 - a;
                let r = ((u32::from(p[0]) * a + bg_r * inv + 127) / 255) as u8;
                let g = ((u32::from(p[1]) * a + bg_g * inv + 127) / 255) as u8;
                let b = ((u32::from(p[2]) * a + bg_b * inv + 127) / 255) as u8;
                bgra.push(b);
                bgra.push(g);
                bgra.push(r);
                bgra.push(255);
            }
            self.cached_icon = Some(CachedIcon {
                size,
                bg_color,
                bgra,
            });
        }
        self.cached_icon.as_ref().map(|c| c.bgra.as_slice())
    }
}

pub struct NativeProgressOverlay {
    pub actions: mpsc::Receiver<OverlayAction>,
    shared: Arc<Mutex<OverlayCardModel>>,
    hwnd: Arc<AtomicIsize>,
    last_sent: Option<OverlayCardModel>,
    join: Option<thread::JoinHandle<()>>,
}

impl NativeProgressOverlay {
    pub fn new(waker: MainWindowWaker) -> Option<Self> {
        let shared = Arc::new(Mutex::new(OverlayCardModel::default()));
        let (action_tx, action_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
        let shared_thread = Arc::clone(&shared);
        let hwnd_slot = Arc::new(AtomicIsize::new(0));
        let hwnd_thread = Arc::clone(&hwnd_slot);

        let join = thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = to_wide_null("ShanchuanRustProgressOverlayV1");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
                lpfnWndProc: Some(overlay_wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: null_mut(),
            };
            RegisterClassExW(&wc);

            let title = to_wide_null("闪传进度");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                CARD_LOGICAL_WIDTH,
                CARD_LOGICAL_HEIGHT,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                let _ = ready_tx.send(Err("CreateWindowExW failed".to_string()));
                return;
            }

            let dwm_rounded = try_enable_dwm_rounded_corners(hwnd);
            let source_icon = image::load_from_memory(include_bytes!("../../assets/app.png"))
                .ok()
                .map(|img| img.to_rgba8());

            let data = Box::new(OverlayWindowData {
                shared: shared_thread,
                action_tx,
                waker,
                model: OverlayCardModel::default(),
                visible: false,
                dwm_rounded,
                last_region_size: (0, 0),
                timer_running: false,
                anim_tick: 0,
                hover: HitTarget::None,
                pressed: HitTarget::None,
                tracking_mouse: false,
                dragging: false,
                drag_start_cursor: POINT { x: 0, y: 0 },
                drag_start_win: POINT { x: 0, y: 0 },
                rects: CardRects {
                    close: zeroed(),
                    cancel: None,
                },
                source_icon,
                cached_icon: None,
            });
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(data) as isize);

            hwnd_thread.store(hwnd as isize, Ordering::SeqCst);
            let _ = ready_tx.send(Ok(hwnd as isize));

            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            hwnd_thread.store(0, Ordering::SeqCst);
        });

        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(_)) => Some(Self {
                actions: action_rx,
                shared,
                hwnd: hwnd_slot,
                last_sent: None,
                join: Some(join),
            }),
            _ => {
                let _ = join.join();
                None
            }
        }
    }

    pub fn update(&mut self, model: &OverlayCardModel) {
        let changed = self.last_sent.as_ref() != Some(model) || model.reposition;
        if !changed {
            return;
        }
        let mut stored = model.clone();
        if let Ok(mut guard) = self.shared.lock() {
            // Preserve a pending reposition flag if the UI thread has not drained the previous update yet.
            let prev_reposition = guard.reposition;
            *guard = stored.clone();
            guard.reposition = stored.reposition || prev_reposition;
        }
        stored.reposition = false;
        self.last_sent = Some(stored);

        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                PostMessageW(raw as HWND, WM_APP_UPDATE, 0, 0);
            }
        }
    }
}

impl Drop for NativeProgressOverlay {
    fn drop(&mut self) {
        let raw = self.hwnd.swap(0, Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                PostMessageW(raw as HWND, WM_APP_QUIT, 0, 0);
            }
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

unsafe fn try_enable_dwm_rounded_corners(hwnd: HWND) -> bool {
    type DwmSetWindowAttributeFn =
        unsafe extern "system" fn(HWND, u32, *const core::ffi::c_void, u32) -> i32;

    let dll_name = to_wide_null("dwmapi.dll");
    let module = LoadLibraryW(dll_name.as_ptr());
    if module.is_null() {
        return false;
    }
    let proc = GetProcAddress(module, c"DwmSetWindowAttribute".as_ptr().cast());
    let ok = if let Some(func_ptr) = proc {
        let func: DwmSetWindowAttributeFn = std::mem::transmute(func_ptr);
        let pref = DWMWCP_ROUND;
        func(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32).cast(),
            size_of::<u32>() as u32,
        ) == 0
    } else {
        false
    };
    FreeLibrary(module);
    ok
}

unsafe fn query_window_dpi(hwnd: HWND) -> i32 {
    type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> u32;

    let dll_name = to_wide_null("user32.dll");
    let module = GetModuleHandleW(dll_name.as_ptr());
    if !module.is_null() {
        if let Some(proc) = GetProcAddress(module, c"GetDpiForWindow".as_ptr().cast()) {
            let func: GetDpiForWindowFn = std::mem::transmute(proc);
            let dpi = func(hwnd);
            if (72..=480).contains(&dpi) {
                return dpi as i32;
            }
        }
    }
    let hdc = GetDC(hwnd);
    if !hdc.is_null() {
        let dpi = GetDeviceCaps(hdc, LOGPIXELSX as i32);
        ReleaseDC(hwnd, hdc);
        if (72..=480).contains(&dpi) {
            return dpi;
        }
    }
    96
}

fn sc(logical: i32, dpi: i32) -> i32 {
    (logical * dpi + 48) / 96
}

unsafe fn active_work_area() -> ScreenRect {
    let mut pt = POINT { x: 0, y: 0 };
    if GetCursorPos(&mut pt) != 0 {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if !monitor.is_null() {
            let mut info: MONITORINFO = zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                return ScreenRect {
                    left: info.rcWork.left,
                    top: info.rcWork.top,
                    right: info.rcWork.right,
                    bottom: info.rcWork.bottom,
                };
            }
        }
    }
    let mut rc: RECT = zeroed();
    if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rc as *mut RECT).cast(), 0) != 0 {
        ScreenRect {
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        }
    } else {
        ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        }
    }
}

fn point_in_rect(pt: POINT, rc: RECT) -> bool {
    pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom
}

fn hit_test(data: &OverlayWindowData, pt: POINT) -> HitTarget {
    if point_in_rect(pt, data.rects.close) {
        return HitTarget::Close;
    }
    if data.model.cancel_enabled {
        if let Some(cancel_rc) = data.rects.cancel {
            if point_in_rect(pt, cancel_rc) {
                return HitTarget::Cancel;
            }
        }
    }
    HitTarget::None
}

unsafe fn sync_overlay_window(hwnd: HWND, data: &mut OverlayWindowData) {
    if let Ok(mut guard) = data.shared.lock() {
        data.model = guard.clone();
        guard.reposition = false;
    }

    if !data.model.visible {
        if data.timer_running {
            KillTimer(hwnd, ANIM_TIMER_ID);
            data.timer_running = false;
        }
        if data.visible {
            ShowWindow(hwnd, SW_HIDE);
            data.visible = false;
            data.hover = HitTarget::None;
            data.pressed = HitTarget::None;
            data.dragging = false;
        }
        return;
    }

    let dpi = query_window_dpi(hwnd);
    let width = sc(CARD_LOGICAL_WIDTH, dpi);
    let height = sc(CARD_LOGICAL_HEIGHT, dpi);
    let inset = sc(CARD_LOGICAL_INSET, dpi);

    if !data.dwm_rounded && data.last_region_size != (width, height) {
        let ellipse = sc(CARD_LOGICAL_RADIUS_WIN10, dpi);
        let rgn = CreateRoundRectRgn(0, 0, width + 1, height + 1, ellipse, ellipse);
        if !rgn.is_null() {
            // SetWindowRgn takes ownership of rgn on success.
            if SetWindowRgn(hwnd, rgn, 1) == 0 {
                DeleteObject(rgn as HGDIOBJ);
            }
        }
        data.last_region_size = (width, height);
    }

    let need_reposition = !data.visible || data.model.reposition;
    if need_reposition {
        let work = active_work_area();
        let (x, y) = compute_top_right_origin(work, width, height, inset);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    } else {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            width,
            height,
            SWP_NOMOVE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }

    if !data.visible {
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        data.visible = true;
    }

    if data.model.indeterminate && !data.timer_running {
        SetTimer(hwnd, ANIM_TIMER_ID, ANIM_INTERVAL_MS, None);
        data.timer_running = true;
    } else if !data.model.indeterminate && data.timer_running {
        KillTimer(hwnd, ANIM_TIMER_ID);
        data.timer_running = false;
    }

    InvalidateRect(hwnd, null(), 0);
}

unsafe fn create_ui_font(height_px: i32, semibold: bool) -> HFONT {
    let face = to_wide_null("Microsoft YaHei UI");
    CreateFontW(
        -height_px,
        0,
        0,
        0,
        if semibold { FW_SEMIBOLD } else { FW_NORMAL } as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_TT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        (DEFAULT_PITCH | FF_SWISS) as u32,
        face.as_ptr(),
    )
}

unsafe fn draw_rounded_box(
    hdc: HDC,
    rc: RECT,
    radius: i32,
    fill_color: u32,
    border_color: Option<u32>,
) {
    let brush: HBRUSH = CreateSolidBrush(fill_color);
    let old_brush = SelectObject(hdc, brush as HGDIOBJ);
    let (pen, owned_pen): (HPEN, bool) = match border_color {
        Some(c) => (CreatePen(PS_SOLID, 1, c), true),
        None => (GetStockObject(NULL_PEN) as HPEN, false),
    };
    let old_pen = SelectObject(hdc, pen as HGDIOBJ);
    RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
    if owned_pen {
        DeleteObject(pen as HGDIOBJ);
    }
    DeleteObject(brush as HGDIOBJ);
}

unsafe fn draw_text_in_rect(
    hdc: HDC,
    font: HFONT,
    color: u32,
    text: &str,
    mut rc: RECT,
    flags: u32,
) {
    if text.is_empty() {
        return;
    }
    let old_font = SelectObject(hdc, font as HGDIOBJ);
    SetTextColor(hdc, color);
    let wide: Vec<u16> = OsStr::new(text).encode_wide().collect();
    DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut rc, flags);
    SelectObject(hdc, old_font);
}

unsafe fn paint_card(hwnd: HWND, data: &mut OverlayWindowData) {
    let mut ps: PAINTSTRUCT = zeroed();
    let screen_dc = BeginPaint(hwnd, &mut ps);
    if screen_dc.is_null() {
        return;
    }

    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let w = (client.right - client.left).max(1);
    let h = (client.bottom - client.top).max(1);

    let mem_dc = CreateCompatibleDC(screen_dc);
    let mem_bmp: HBITMAP = CreateCompatibleBitmap(screen_dc, w, h);
    let old_bmp = SelectObject(mem_dc, mem_bmp as HGDIOBJ);

    let dpi = query_window_dpi(hwnd);
    let s = |v: i32| sc(v, dpi);
    let model = data.model.clone();
    let pal = Palette::from_model(&model);

    SetBkMode(mem_dc, TRANSPARENT as i32);

    // 1. Card background & crisp 1px outer border
    let bg_brush = CreateSolidBrush(pal.bg);
    FillRect(mem_dc, &client, bg_brush);
    DeleteObject(bg_brush as HGDIOBJ);

    let border_ellipse = if data.dwm_rounded {
        s(CARD_LOGICAL_RADIUS_WIN11)
    } else {
        s(CARD_LOGICAL_RADIUS_WIN10)
    };
    draw_rounded_box(
        mem_dc,
        RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        },
        border_ellipse,
        pal.bg,
        Some(pal.border),
    );

    // 2. Create fonts for this paint pass
    let font_header = create_ui_font(s(14), true);
    let font_title = create_ui_font(s(15), true);
    let font_phase = create_ui_font(s(13), true);
    let font_small = create_ui_font(s(12), false);
    let font_badge = create_ui_font(s(11), true);

    let pad_x = s(16);
    let right_x = w - pad_x;

    // 3. Header row: Brand icon + Title + optional Preview pill + Close button (×)
    let icon_size = s(24);
    let icon_x = pad_x;
    let icon_y = s(15);
    if let Some(bgra) = data.ensure_icon_bitmap(icon_size, pal.bg) {
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: icon_size,
            biHeight: -icon_size, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        SetDIBitsToDevice(
            mem_dc,
            icon_x,
            icon_y,
            icon_size as u32,
            icon_size as u32,
            0,
            0,
            0,
            icon_size as u32,
            bgra.as_ptr().cast(),
            &bmi,
            DIB_RGB_COLORS,
        );
    }

    let close_size = s(24);
    let close_rect = RECT {
        left: right_x - close_size,
        top: s(15),
        right: right_x,
        bottom: s(15) + close_size,
    };
    data.rects.close = close_rect;

    if data.hover == HitTarget::Close || data.pressed == HitTarget::Close {
        let hover_fill = if data.pressed == HitTarget::Close {
            pal.btn_pressed_bg
        } else {
            pal.close_hover_bg
        };
        draw_rounded_box(mem_dc, close_rect, s(8), hover_fill, None);
    }
    // Crisp geometric X centered inside close_rect
    {
        let pen_w = (dpi / 72).max(1);
        let pen = CreatePen(PS_SOLID, pen_w, pal.close_fg);
        let old_pen = SelectObject(mem_dc, pen as HGDIOBJ);
        let cx = (close_rect.left + close_rect.right) / 2;
        let cy = (close_rect.top + close_rect.bottom) / 2;
        let arm = s(4).max(3);
        MoveToEx(mem_dc, cx - arm, cy - arm, null_mut());
        LineTo(mem_dc, cx + arm + 1, cy + arm + 1);
        MoveToEx(mem_dc, cx + arm, cy - arm, null_mut());
        LineTo(mem_dc, cx - arm - 1, cy + arm + 1);
        SelectObject(mem_dc, old_pen);
        DeleteObject(pen as HGDIOBJ);
    }

    let title_x = icon_x + icon_size + s(10);
    let header_right = if model.preview_badge.is_some() {
        close_rect.left - s(56)
    } else {
        close_rect.left - s(8)
    };
    draw_text_in_rect(
        mem_dc,
        font_header,
        pal.text_primary,
        &model.header_title,
        RECT {
            left: title_x,
            top: s(14),
            right: header_right,
            bottom: s(40),
        },
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    if let Some(badge) = &model.preview_badge {
        let badge_w = s(44);
        let badge_rc = RECT {
            left: close_rect.left - s(8) - badge_w,
            top: s(17),
            right: close_rect.left - s(8),
            bottom: s(37),
        };
        draw_rounded_box(mem_dc, badge_rc, s(10), pal.badge_bg, None);
        draw_text_in_rect(
            mem_dc,
            font_badge,
            pal.badge_fg,
            badge,
            badge_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }

    // 4. Item title
    draw_text_in_rect(
        mem_dc,
        font_title,
        pal.text_primary,
        &model.item_title,
        RECT {
            left: pad_x,
            top: s(48),
            right: right_x,
            bottom: s(70),
        },
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    // 5. Phase indicator dot + phase text + right-aligned percentage
    {
        let dot_size = s(8);
        let dot_y = s(80);
        let dot_brush = CreateSolidBrush(pal.accent);
        let old_brush = SelectObject(mem_dc, dot_brush as HGDIOBJ);
        let old_pen = SelectObject(mem_dc, GetStockObject(NULL_PEN));
        Ellipse(
            mem_dc,
            pad_x,
            dot_y,
            pad_x + dot_size,
            dot_y + dot_size,
        );
        SelectObject(mem_dc, old_pen);
        SelectObject(mem_dc, old_brush);
        DeleteObject(dot_brush as HGDIOBJ);
    }

    draw_text_in_rect(
        mem_dc,
        font_phase,
        pal.accent,
        &model.phase_label,
        RECT {
            left: pad_x + s(14),
            top: s(74),
            right: right_x - s(76),
            bottom: s(94),
        },
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    draw_text_in_rect(
        mem_dc,
        font_phase,
        pal.text_secondary,
        &model.progress_label,
        RECT {
            left: right_x - s(80),
            top: s(74),
            right: right_x,
            bottom: s(94),
        },
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    // 6. Progress bar track + fill (determinate or smooth indeterminate pill)
    let bar_h = s(8).max(6);
    let bar_rc = RECT {
        left: pad_x,
        top: s(100),
        right: right_x,
        bottom: s(100) + bar_h,
    };
    draw_rounded_box(mem_dc, bar_rc, bar_h, pal.track_bg, None);

    let bar_w = (bar_rc.right - bar_rc.left).max(1);
    if model.indeterminate {
        let seg_w = ((bar_w as f64) * 0.30).round() as i32;
        let travel = (bar_w - seg_w).max(1);
        let phase = (f64::from(data.anim_tick % 48) / 48.0) * std::f64::consts::TAU;
        let t = (1.0 - phase.cos()) * 0.5; // smooth 0..1..0 oscillation
        let fill_left = bar_rc.left + (t * travel as f64).round() as i32;
        let fill_rc = RECT {
            left: fill_left,
            top: bar_rc.top,
            right: (fill_left + seg_w).min(bar_rc.right),
            bottom: bar_rc.bottom,
        };
        draw_rounded_box(mem_dc, fill_rc, bar_h, pal.accent, None);
    } else if let Some(frac) = model.fraction {
        let clamped = frac.clamp(0.0, 1.0);
        if clamped > 0.0 {
            let fill_w = ((bar_w as f64) * clamped).round() as i32;
            let fill_w = fill_w.max(bar_h).min(bar_w);
            let fill_rc = RECT {
                left: bar_rc.left,
                top: bar_rc.top,
                right: bar_rc.left + fill_w,
                bottom: bar_rc.bottom,
            };
            draw_rounded_box(mem_dc, fill_rc, bar_h, pal.accent, None);
        }
    }

    // 7. Bytes line & 2-line detail
    draw_text_in_rect(
        mem_dc,
        font_small,
        pal.text_secondary,
        &model.bytes_label,
        RECT {
            left: pad_x,
            top: s(114),
            right: right_x,
            bottom: s(132),
        },
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    draw_text_in_rect(
        mem_dc,
        font_small,
        pal.text_secondary,
        &model.detail_label,
        RECT {
            left: pad_x,
            top: s(134),
            right: right_x,
            bottom: s(168),
        },
        DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    // 8. Divider line
    {
        let div_brush = CreateSolidBrush(pal.divider);
        let div_rc = RECT {
            left: pad_x,
            top: s(173),
            right: right_x,
            bottom: s(173) + 1,
        };
        FillRect(mem_dc, &div_rc, div_brush);
        DeleteObject(div_brush as HGDIOBJ);
    }

    // 9. Footer: queue status + optional Cancel / End Preview button
    let btn_w = s(96);
    let queue_right = if model.cancel_label.is_some() {
        right_x - btn_w - s(10)
    } else {
        right_x
    };
    draw_text_in_rect(
        mem_dc,
        font_small,
        pal.text_secondary,
        &model.queue_label,
        RECT {
            left: pad_x,
            top: s(180),
            right: queue_right,
            bottom: s(204),
        },
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    if let Some(label) = &model.cancel_label {
        let cancel_rc = RECT {
            left: right_x - btn_w,
            top: s(179),
            right: right_x,
            bottom: s(205),
        };
        data.rects.cancel = Some(cancel_rc);
        let btn_fill = if !model.cancel_enabled {
            pal.btn_bg
        } else if data.pressed == HitTarget::Cancel {
            pal.btn_pressed_bg
        } else if data.hover == HitTarget::Cancel {
            pal.btn_hover_bg
        } else {
            pal.btn_bg
        };
        let btn_fg = if model.cancel_enabled {
            pal.text_primary
        } else {
            pal.btn_disabled_fg
        };
        draw_rounded_box(mem_dc, cancel_rc, s(8), btn_fill, Some(pal.btn_border));
        draw_text_in_rect(
            mem_dc,
            font_small,
            btn_fg,
            label,
            cancel_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    } else {
        data.rects.cancel = None;
    }

    // Clean up fonts
    DeleteObject(font_header as HGDIOBJ);
    DeleteObject(font_title as HGDIOBJ);
    DeleteObject(font_phase as HGDIOBJ);
    DeleteObject(font_small as HGDIOBJ);
    DeleteObject(font_badge as HGDIOBJ);

    // Blit off-screen buffer to window
    BitBlt(screen_dc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    DeleteObject(mem_bmp as HGDIOBJ);
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

fn lparam_point(lparam: LPARAM) -> POINT {
    let x = (lparam as u32 & 0xFFFF) as i16 as i32;
    let y = ((lparam as u32 >> 16) & 0xFFFF) as i16 as i32;
    POINT { x, y }
}

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayWindowData;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let data = &mut *ptr;

    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_APP_UPDATE => {
            sync_overlay_window(hwnd, data);
            0
        }
        WM_APP_QUIT | WM_CLOSE => {
            if data.timer_running {
                KillTimer(hwnd, ANIM_TIMER_ID);
                data.timer_running = false;
            }
            DestroyWindow(hwnd);
            0
        }
        WM_TIMER => {
            if wparam == ANIM_TIMER_ID && data.visible && data.model.indeterminate {
                data.anim_tick = data.anim_tick.wrapping_add(1);
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_PAINT => {
            paint_card(hwnd, data);
            0
        }
        WM_SETCURSOR => {
            let mut pt = POINT { x: 0, y: 0 };
            let mut rc: RECT = zeroed();
            if GetCursorPos(&mut pt) != 0 && GetWindowRect(hwnd, &mut rc) != 0 {
                let client_pt = POINT {
                    x: pt.x - rc.left,
                    y: pt.y - rc.top,
                };
                let cursor_id = if hit_test(data, client_pt) != HitTarget::None {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                SetCursor(LoadCursorW(null_mut(), cursor_id));
                return 1;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            if data.dragging {
                let mut cur = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut cur) != 0 {
                    let dx = cur.x - data.drag_start_cursor.x;
                    let dy = cur.y - data.drag_start_cursor.y;
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        data.drag_start_win.x + dx,
                        data.drag_start_win.y + dy,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                return 0;
            }
            if !data.tracking_mouse {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                data.tracking_mouse = true;
            }
            let target = hit_test(data, lparam_point(lparam));
            if data.hover != target {
                data.hover = target;
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            data.tracking_mouse = false;
            if data.hover != HitTarget::None {
                data.hover = HitTarget::None;
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_LBUTTONDOWN => {
            let pt = lparam_point(lparam);
            let target = hit_test(data, pt);
            if target != HitTarget::None {
                data.pressed = target;
                SetCapture(hwnd);
                InvalidateRect(hwnd, null(), 0);
            } else {
                let mut cur = POINT { x: 0, y: 0 };
                let mut rc: RECT = zeroed();
                if GetCursorPos(&mut cur) != 0 && GetWindowRect(hwnd, &mut rc) != 0 {
                    data.dragging = true;
                    data.drag_start_cursor = cur;
                    data.drag_start_win = POINT {
                        x: rc.left,
                        y: rc.top,
                    };
                    SetCapture(hwnd);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            if data.dragging {
                data.dragging = false;
                return 0;
            }
            let pressed = data.pressed;
            data.pressed = HitTarget::None;
            let released_on = hit_test(data, lparam_point(lparam));
            InvalidateRect(hwnd, null(), 0);
            if pressed != HitTarget::None && pressed == released_on {
                match pressed {
                    HitTarget::Close => {
                        let _ = data.action_tx.send(OverlayAction::Dismiss {
                            task_id: data.model.task_id,
                            is_preview: data.model.is_preview,
                        });
                        data.waker.wake();
                    }
                    HitTarget::Cancel => {
                        if data.model.cancel_enabled {
                            let _ = data.action_tx.send(OverlayAction::Cancel {
                                task_id: data.model.task_id,
                                is_preview: data.model.is_preview,
                            });
                            data.waker.wake();
                        }
                    }
                    HitTarget::None => {}
                }
            }
            0
        }
        WM_DESTROY => {
            if data.timer_running {
                KillTimer(hwnd, ANIM_TIMER_ID);
                data.timer_running = false;
            }
            PostQuitMessage(0);
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
