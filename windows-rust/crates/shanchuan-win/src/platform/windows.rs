use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use shanchuan_core::i18n::{tr, tr_fmt, Language};
use shanchuan_core::models::ShortcutOptions;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_NOT_FOUND, HANDLE, HWND, LPARAM,
};
use windows_sys::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
    CRED_TYPE_GENERIC,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, SendInput, UnregisterHotKey, INPUT, INPUT_0, INPUT_KEYBOARD,
    KEYBDINPUT, KEYEVENTF_KEYUP, MOD_NOREPEAT, VK_CONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows_sys::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetMessageW, GetWindow, GetWindowTextLengthW, GetWindowTextW, IsIconic,
    IsWindow, IsWindowVisible, PostMessageW, PostThreadMessageW, GW_OWNER, MSG, WM_HOTKEY,
    WM_PAINT, WM_QUIT,
};

use super::{ClipboardContent, CredentialStoreBackend, HotkeyEvent, HotkeyHandle, TrayCommand};

const CREDENTIAL_TARGET: &str = "ShanchuanRust/FTP";
const RELAY_TOKEN_TARGET: &str = "ShanchuanRust/RelayToken";
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const HOTKEY_COPY_ID: i32 = 1;
const HOTKEY_PASTE_ID: i32 = 2;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Wakes the main eframe/winit event loop even when the main window is minimized or hidden
/// to the system tray (`SW_HIDE`), where Win32 stops synthesizing `WM_PAINT` from `RedrawWindow`.
#[derive(Clone)]
pub struct MainWindowWaker {
    ctx: egui::Context,
    hwnd: Arc<AtomicIsize>,
}

impl MainWindowWaker {
    pub fn new(ctx: egui::Context) -> Self {
        Self {
            ctx,
            hwnd: Arc::new(AtomicIsize::new(0)),
        }
    }

    pub fn bind_current_thread_window(&self) {
        if self.hwnd.load(Ordering::Relaxed) != 0 {
            return;
        }
        if let Some(hwnd) = find_main_window_on_current_thread() {
            self.hwnd.store(hwnd as isize, Ordering::SeqCst);
        }
    }

    pub fn wake(&self) {
        self.ctx.request_repaint();
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = raw as HWND;
            unsafe {
                if IsWindow(hwnd) != 0 && (IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0) {
                    PostMessageW(hwnd, WM_PAINT, 0, 0);
                }
            }
        }
    }
}

/// Periodic low-overhead pump that keeps receive polling, auto-update polling, and desktop
/// progress notification updates alive while the main window is hidden to the tray or minimized.
pub struct HiddenWindowHeartbeat {
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl HiddenWindowHeartbeat {
    pub fn start(waker: MainWindowWaker) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                let raw = waker.hwnd.load(Ordering::Acquire);
                let hidden_or_minimized = if raw != 0 {
                    let hwnd = raw as HWND;
                    unsafe {
                        IsWindow(hwnd) != 0 && (IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0)
                    }
                } else {
                    false
                };
                if hidden_or_minimized {
                    unsafe {
                        PostMessageW(raw as HWND, WM_PAINT, 0, 0);
                    }
                    thread::sleep(Duration::from_millis(160));
                } else {
                    thread::sleep(Duration::from_millis(320));
                }
            }
        });
        Self {
            stop,
            join: Some(join),
        }
    }
}

impl Drop for HiddenWindowHeartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

struct EnumMainWindowState {
    matched_title: HWND,
    fallback_visible: HWND,
}

unsafe extern "system" fn enum_thread_window_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
    let state = &mut *(lparam as *mut EnumMainWindowState);
    if !GetWindow(hwnd, GW_OWNER).is_null() {
        return 1;
    }
    let len = GetWindowTextLengthW(hwnd);
    if len > 0 {
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if copied > 0 {
            let title = String::from_utf16_lossy(&buf[..copied as usize]);
            if title == "闪传" || title == "Shanchuan" {
                state.matched_title = hwnd;
                return 0;
            }
        }
    }
    if state.fallback_visible.is_null() && IsWindowVisible(hwnd) != 0 {
        state.fallback_visible = hwnd;
    }
    1
}

fn find_main_window_on_current_thread() -> Option<HWND> {
    let mut state = EnumMainWindowState {
        matched_title: null_mut(),
        fallback_visible: null_mut(),
    };
    unsafe {
        EnumThreadWindows(
            GetCurrentThreadId(),
            Some(enum_thread_window_proc),
            (&mut state as *mut EnumMainWindowState) as LPARAM,
        );
    }
    if !state.matched_title.is_null() {
        Some(state.matched_title)
    } else if !state.fallback_visible.is_null() {
        Some(state.fallback_visible)
    } else {
        None
    }
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

unsafe impl Send for SingleInstanceGuard {}

impl SingleInstanceGuard {
    pub fn acquire() -> Option<Self> {
        let name = to_wide_null("Local\\ShanchuanRustSingleInstance");
        unsafe {
            let handle = CreateMutexW(null(), 1, name.as_ptr());
            if handle.is_null() {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self { handle })
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

pub struct SystemCredentialStore;

impl SystemCredentialStore {
    pub fn new() -> Self {
        Self
    }

    fn read_target(target_name: &str, lang: Language) -> Result<Option<String>, String> {
        let target = to_wide_null(target_name);
        let mut cred_ptr: *mut CREDENTIALW = null_mut();
        unsafe {
            let ok = CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr);
            if ok == 0 {
                let err = GetLastError();
                if err == ERROR_NOT_FOUND {
                    return Ok(None);
                }
                return Err(tr_fmt(lang, "err.credential_read", &[&format!("Win32 {err}")]));
            }
            let result = if cred_ptr.is_null() {
                None
            } else {
                let cred = &*cred_ptr;
                if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
                    Some(String::new())
                } else {
                    let u16_len = (cred.CredentialBlobSize as usize) / 2;
                    let slice = std::slice::from_raw_parts(
                        cred.CredentialBlob as *const u16,
                        u16_len,
                    );
                    Some(String::from_utf16_lossy(slice))
                }
            };
            if !cred_ptr.is_null() {
                CredFree(cred_ptr as *const _);
            }
            Ok(result)
        }
    }

    fn save_target(
        target_name: &str,
        account_name: &str,
        secret: &str,
        lang: Language,
    ) -> Result<(), String> {
        let mut target = to_wide_null(target_name);
        let mut user = to_wide_null(account_name);
        let utf16: Vec<u16> = secret.encode_utf16().collect();
        let byte_len = (utf16.len() * 2) as u32;
        let mut cred: CREDENTIALW = unsafe { zeroed() };
        cred.Type = CRED_TYPE_GENERIC;
        cred.TargetName = target.as_mut_ptr();
        cred.UserName = user.as_mut_ptr();
        cred.CredentialBlobSize = byte_len;
        cred.CredentialBlob = utf16.as_ptr() as *mut u8;
        cred.Persist = CRED_PERSIST_LOCAL_MACHINE;

        unsafe {
            if CredWriteW(&cred, 0) == 0 {
                let err = GetLastError();
                return Err(tr_fmt(lang, "err.credential_save", &[&format!("Win32 {err}")]));
            }
        }
        Ok(())
    }

    fn delete_target(target_name: &str, lang: Language) -> Result<(), String> {
        let target = to_wide_null(target_name);
        unsafe {
            if CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) == 0 {
                let err = GetLastError();
                if err != ERROR_NOT_FOUND {
                    return Err(tr_fmt(lang, "err.credential_save", &[&format!("Win32 {err}")]));
                }
            }
        }
        Ok(())
    }
}

impl CredentialStoreBackend for SystemCredentialStore {
    fn read(&self, lang: Language) -> Result<Option<String>, String> {
        Self::read_target(CREDENTIAL_TARGET, lang)
    }

    fn save(&self, password: &str, lang: Language) -> Result<(), String> {
        Self::save_target(CREDENTIAL_TARGET, "FTP", password, lang)
    }

    fn delete(&self, lang: Language) -> Result<(), String> {
        Self::delete_target(CREDENTIAL_TARGET, lang)
    }

    fn read_relay_token(&self, lang: Language) -> Result<Option<String>, String> {
        Self::read_target(RELAY_TOKEN_TARGET, lang)
    }

    fn save_relay_token(&self, token: &str, lang: Language) -> Result<(), String> {
        Self::save_target(RELAY_TOKEN_TARGET, "RelayToken", token, lang)
    }

    fn delete_relay_token(&self, lang: Language) -> Result<(), String> {
        Self::delete_target(RELAY_TOKEN_TARGET, lang)
    }
}

pub fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value_name = to_wide_null("ShanchuanRust");
    unsafe {
        let mut hkey: HKEY = null_mut();
        let status = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut hkey);
        if status != 0 {
            return Err(format!("RegOpenKeyExW failed: {status}"));
        }
        let outcome = if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let quoted = format!("\"{}\"", exe.to_string_lossy());
            let data = to_wide_null(&quoted);
            let res = RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            );
            if res == 0 {
                Ok(())
            } else {
                Err(format!("RegSetValueExW failed: {res}"))
            }
        } else {
            let res = RegDeleteValueW(hkey, value_name.as_ptr());
            if res == 0 || res == 2 {
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed: {res}"))
            }
        };
        RegCloseKey(hkey);
        outcome
    }
}

pub fn clipboard_sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn open_clipboard_retry() -> bool {
    for _ in 0..10 {
        unsafe {
            if OpenClipboard(null_mut() as HWND) != 0 {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    false
}

pub fn read_clipboard() -> Option<ClipboardContent> {
    if !open_clipboard_retry() {
        return None;
    }
    let result = unsafe {
        if IsClipboardFormatAvailable(CF_HDROP) != 0 {
            let handle = GetClipboardData(CF_HDROP);
            if !handle.is_null() {
                let hdrop = handle as HDROP;
                let count = DragQueryFileW(hdrop, u32::MAX, null_mut(), 0);
                let mut paths = Vec::with_capacity(count as usize);
                for idx in 0..count {
                    let len = DragQueryFileW(hdrop, idx, null_mut(), 0);
                    if len > 0 {
                        let mut buf = vec![0u16; (len as usize) + 1];
                        DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), len + 1);
                        if let Some(pos) = buf.iter().position(|&c| c == 0) {
                            buf.truncate(pos);
                        }
                        paths.push(String::from_utf16_lossy(&buf));
                    }
                }
                if !paths.is_empty() {
                    Some(ClipboardContent::Files(paths))
                } else {
                    None
                }
            } else {
                None
            }
        } else if IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if !handle.is_null() {
                let ptr = GlobalLock(handle) as *const u16;
                if !ptr.is_null() {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                    GlobalUnlock(handle);
                    if !text.is_empty() {
                        Some(ClipboardContent::Text(text))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };
    unsafe {
        CloseClipboard();
    }
    result
}

pub fn write_clipboard_text(text: &str) -> Result<(), String> {
    if !open_clipboard_retry() {
        return Err("OpenClipboard failed".to_string());
    }
    let wide = to_wide_null(text);
    let byte_len = wide.len() * 2;
    let res = unsafe {
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if mem.is_null() {
            Err("GlobalAlloc failed".to_string())
        } else {
            let ptr = GlobalLock(mem) as *mut u16;
            if ptr.is_null() {
                Err("GlobalLock failed".to_string())
            } else {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                GlobalUnlock(mem);
                if SetClipboardData(CF_UNICODETEXT, mem).is_null() {
                    Err("SetClipboardData failed".to_string())
                } else {
                    Ok(())
                }
            }
        }
    };
    unsafe {
        CloseClipboard();
    }
    res
}

pub fn write_clipboard_files(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    if !open_clipboard_retry() {
        return Err("OpenClipboard failed".to_string());
    }
    let mut wide_list: Vec<u16> = Vec::new();
    for path in paths {
        wide_list.extend(OsStr::new(path).encode_wide());
        wide_list.push(0);
    }
    wide_list.push(0);

    let header_size = size_of::<DROPFILES>();
    let total_bytes = header_size + wide_list.len() * 2;
    let res = unsafe {
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, total_bytes);
        if mem.is_null() {
            Err("GlobalAlloc failed".to_string())
        } else {
            let ptr = GlobalLock(mem) as *mut u8;
            if ptr.is_null() {
                Err("GlobalLock failed".to_string())
            } else {
                let mut df: DROPFILES = zeroed();
                df.pFiles = header_size as u32;
                df.fWide = 1;
                std::ptr::copy_nonoverlapping(&df as *const DROPFILES as *const u8, ptr, header_size);
                std::ptr::copy_nonoverlapping(
                    wide_list.as_ptr() as *const u8,
                    ptr.add(header_size),
                    wide_list.len() * 2,
                );
                GlobalUnlock(mem);
                if SetClipboardData(CF_HDROP, mem).is_null() {
                    Err("SetClipboardData CF_HDROP failed".to_string())
                } else {
                    Ok(())
                }
            }
        }
    };
    unsafe {
        CloseClipboard();
    }
    res
}

fn wait_modifiers_released() {
    let deadline = Instant::now() + Duration::from_millis(600);
    let keys = [
        VK_CONTROL as i32,
        VK_LMENU as i32,
        VK_RMENU as i32,
        VK_LSHIFT as i32,
        VK_RSHIFT as i32,
        VK_LWIN as i32,
        VK_RWIN as i32,
    ];
    while Instant::now() < deadline {
        let any_down = keys
            .iter()
            .any(|&vk| unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 });
        if !any_down {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn send_ctrl_chord(vk: u16) {
    wait_modifiers_released();
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
    }
}

pub fn send_native_copy() {
    send_ctrl_chord(0x43); // 'C'
}

pub fn send_native_paste() {
    send_ctrl_chord(0x56); // 'V'
}

struct HotkeyThreadGuard {
    thread_id: u32,
    join: Option<thread::JoinHandle<()>>,
}

impl Drop for HotkeyThreadGuard {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

pub fn register_hotkeys_impl(
    options: &ShortcutOptions,
    lang: Language,
    waker: MainWindowWaker,
) -> HotkeyHandle {
    let (tx, rx) = mpsc::channel();
    if !options.enabled {
        return HotkeyHandle::new(rx, tr(lang, "log.hotkey_disabled"), Box::new(()));
    }
    if let Some(err) = options.validate(lang) {
        return HotkeyHandle::new(rx, err, Box::new(()));
    }

    let copy = options.copy.clone();
    let paste = options.paste.clone();
    let copy_label = copy.display_name(lang);
    let paste_label = paste.display_name(lang);
    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();

    let join = thread::spawn(move || unsafe {
        let tid = GetCurrentThreadId();
        let copy_ok = RegisterHotKey(
            null_mut(),
            HOTKEY_COPY_ID,
            copy.modifiers | MOD_NOREPEAT,
            copy.virtual_key,
        ) != 0;
        let paste_ok = if copy_ok {
            RegisterHotKey(
                null_mut(),
                HOTKEY_PASTE_ID,
                paste.modifiers | MOD_NOREPEAT,
                paste.virtual_key,
            ) != 0
        } else {
            false
        };

        if !copy_ok || !paste_ok {
            if copy_ok {
                UnregisterHotKey(null_mut(), HOTKEY_COPY_ID);
            }
            let err = GetLastError();
            let _ = ready_tx.send(Err(format!("RegisterHotKey failed (Win32 {err})")));
            return;
        }

        let _ = ready_tx.send(Ok(tid));

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY {
                match msg.wParam as i32 {
                    HOTKEY_COPY_ID => {
                        let _ = tx.send(HotkeyEvent::CopyTriggered);
                        waker.wake();
                    }
                    HOTKEY_PASTE_ID => {
                        let _ = tx.send(HotkeyEvent::PasteTriggered);
                        waker.wake();
                    }
                    _ => {}
                }
            }
        }
        UnregisterHotKey(null_mut(), HOTKEY_COPY_ID);
        UnregisterHotKey(null_mut(), HOTKEY_PASTE_ID);
    });

    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(thread_id)) => {
            let status = tr_fmt(lang, "log.hotkey_registered", &[&copy_label, &paste_label]);
            HotkeyHandle::new(
                rx,
                status,
                Box::new(HotkeyThreadGuard {
                    thread_id,
                    join: Some(join),
                }),
            )
        }
        Ok(Err(err)) => {
            let _ = join.join();
            HotkeyHandle::new(rx, err, Box::new(()))
        }
        Err(_) => HotkeyHandle::new(rx, "Hotkey thread timeout".to_string(), Box::new(())),
    }
}

pub struct TrayController {
    pub commands: mpsc::Receiver<TrayCommand>,
    _tray: TrayIcon,
    show_item: MenuItem,
    progress_item: MenuItem,
    quit_item: MenuItem,
}

impl TrayController {
    pub fn new(lang: Language, waker: MainWindowWaker) -> Option<Self> {
        let icon_bytes = include_bytes!("../../assets/app.png");
        let img = image::load_from_memory(icon_bytes).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        let icon = Icon::from_rgba(img.into_raw(), w, h).ok()?;

        let show_id = MenuId::new("show_window");
        let progress_id = MenuId::new("show_progress_card");
        let quit_id = MenuId::new("quit_app");
        let show_item =
            MenuItem::with_id(show_id.clone(), tr(lang, "action.show_window"), true, None);
        let progress_item = MenuItem::with_id(
            progress_id.clone(),
            tr(lang, "action.show_progress_card"),
            true,
            None,
        );
        let quit_item = MenuItem::with_id(quit_id.clone(), tr(lang, "action.quit"), true, None);
        let menu = Menu::new();
        let _ = menu.append(&show_item);
        let _ = menu.append(&progress_item);
        let _ = menu.append(&quit_item);

        let tray = TrayIconBuilder::new()
            .with_tooltip(tr(lang, "app.name"))
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .build()
            .ok()?;

        let (tx, rx) = mpsc::channel();
        let tx_menu = tx.clone();
        let waker_menu = waker.clone();
        thread::spawn(move || {
            let menu_rx = MenuEvent::receiver();
            while let Ok(event) = menu_rx.recv() {
                if event.id == show_id {
                    let _ = tx_menu.send(TrayCommand::ShowWindow);
                    waker_menu.wake();
                } else if event.id == progress_id {
                    let _ = tx_menu.send(TrayCommand::ShowProgressCard);
                    waker_menu.wake();
                } else if event.id == quit_id {
                    let _ = tx_menu.send(TrayCommand::Quit);
                    waker_menu.wake();
                    break;
                }
            }
        });

        thread::spawn(move || {
            let tray_rx = TrayIconEvent::receiver();
            while let Ok(event) = tray_rx.recv() {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    let _ = tx.send(TrayCommand::ShowWindow);
                    waker.wake();
                }
            }
        });

        Some(Self {
            commands: rx,
            _tray: tray,
            show_item,
            progress_item,
            quit_item,
        })
    }

    pub fn update_language(&mut self, lang: Language) {
        self.show_item.set_text(tr(lang, "action.show_window"));
        self.progress_item
            .set_text(tr(lang, "action.show_progress_card"));
        self.quit_item.set_text(tr(lang, "action.quit"));
        let _ = self._tray.set_tooltip(Some(tr(lang, "app.name")));
    }
}
