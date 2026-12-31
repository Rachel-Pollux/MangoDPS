// SPDX-License-Identifier: AGPL-3.0-only
//! Windows 安全透明桌面悬浮窗控制器（纯 Win32 FFI，零新增依赖）：
//! - 无焦点智能置顶（不注入游戏进程、不 Hook DirectX；游戏设为无边框窗口/窗口化即可叠加）
//! - 切到非游戏窗口（浏览器/桌面/聊天软件）时自动取消置顶，允许正常遮挡与最小化
//! - 独立 Win32 全局热键线程仅注册 Alt+F8（绝不抢占游戏裸 F8 快捷栏）+ 主线程同步切换 WS_EX_TRANSPARENT
//! - 提供 `OverlayControllerHandle::shutdown()` 优雅反注册热键并退出全部后台线程

use serde::Serialize;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

const HWND_TOPMOST: isize = -1;
const HWND_NOTOPMOST: isize = -2;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_FRAMECHANGED: u32 = 0x0020;

const GWL_EXSTYLE: i32 = -20;
const WS_EX_LAYERED: isize = 0x0008_0000;
const WS_EX_TRANSPARENT: isize = 0x0000_0020;

const WM_HOTKEY: u32 = 0x0312;
const WM_QUIT: u32 = 0x0012;
const MOD_ALT: u32 = 0x0001;
const MOD_NOREPEAT: u32 = 0x4000;
const VK_MENU: i32 = 0x12;
const VK_F8: u32 = 0x77;
const HOTKEY_ID_ALT_F8: i32 = 2;

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
    l_private: u32,
}

#[link(name = "user32")]
extern "system" {
    fn GetForegroundWindow() -> *mut c_void;
    fn GetWindowTextW(hwnd: *mut c_void, lp_string: *mut u16, n_max_count: i32) -> i32;
    fn GetClassNameW(hwnd: *mut c_void, lp_class_name: *mut u16, n_max_count: i32) -> i32;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
    fn SetWindowPos(
        hwnd: *mut c_void,
        hwnd_insert_after: *mut c_void,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        u_flags: u32,
    ) -> i32;
    fn GetWindowLongPtrW(hwnd: *mut c_void, n_index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: *mut c_void, n_index: i32, dw_new_long: isize) -> isize;
    fn IsIconic(hwnd: *mut c_void) -> i32;
    fn GetAsyncKeyState(v_key: i32) -> i16;
    fn RegisterHotKey(hwnd: *mut c_void, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: *mut c_void, id: i32) -> i32;
    fn GetMessageW(
        lp_msg: *mut Msg,
        hwnd: *mut c_void,
        w_msg_filter_min: u32,
        w_msg_filter_max: u32,
    ) -> i32;
    fn PostThreadMessageW(id_thread: u32, msg: u32, w_param: usize, l_param: isize) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> *mut c_void;
    fn QueryFullProcessImageNameW(
        h_process: *mut c_void,
        dw_flags: u32,
        lp_exe_name: *mut u16,
        lpdw_size: *mut u32,
    ) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayStatePayload {
    pub click_through: bool,
    pub game_focused: bool,
    pub pinned: bool,
}

fn get_window_title(hwnd: *mut c_void) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn get_window_class(hwnd: *mut c_void) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn get_process_exe_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size);
        CloseHandle(handle);
        if ok != 0 && size > 0 {
            let full = String::from_utf16_lossy(&buf[..size as usize]);
            full.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
        } else {
            String::new()
        }
    }
}

fn is_game_window(hwnd: *mut c_void) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let title = get_window_title(hwnd).to_lowercase();
    let cls = get_window_class(hwnd);
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    let exe = get_process_exe_name(pid);

    // 明确排除常见非游戏窗口，避免误判
    if exe.contains("mango")
        || exe.contains("star-rdps")
        || exe.contains("explorer")
        || exe.contains("chrome")
        || exe.contains("msedge")
        || exe.contains("firefox")
        || exe.contains("code.exe")
        || exe.contains("wechat")
        || exe.contains("qq.exe")
    {
        return false;
    }

    if title.contains("星痕共鸣")
        || title.contains("blue protocol")
        || title.contains("star resonance")
    {
        return true;
    }

    // Unity 客户端窗口类兜底识别
    if cls == "UnityWndClass"
        && (title.contains("星痕")
            || title.contains("star")
            || title.contains("blue")
            || title.contains("bpsr"))
    {
        return true;
    }

    exe == "star.exe"
        || exe == "bpsr.exe"
        || exe.contains("bpsr_cn")
        || exe.contains("bpsr")
        || exe.contains("starresonance")
        || exe.contains("blueprotocol")
        || exe.contains("xhgm")
        || exe.contains("star-win64-shipping")
        || exe.contains("client-win64-shipping")
}

fn set_topmost_no_activate(hwnd: *mut c_void, topmost: bool) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        if IsIconic(hwnd) != 0 {
            return;
        }
        let insert_after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST } as *mut c_void;
        SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

fn sync_win32_click_through(hwnd: *mut c_void, enabled: bool) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = if enabled {
            cur | WS_EX_LAYERED | WS_EX_TRANSPARENT
        } else {
            cur & !WS_EX_TRANSPARENT
        };
        if next != cur {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// 统一在主 UI 线程同步 Tauri `set_ignore_cursor_events` 与 Win32 `WS_EX_TRANSPARENT`，
/// 确保开启/退出鼠标穿透 100% 生效（按钮切换与全局 F8 / Alt+F8 复用同一路径）。
pub fn apply_click_through(
    app: &AppHandle,
    click_through: &Arc<AtomicBool>,
    game_focused: &Arc<AtomicBool>,
    pinned: &Arc<AtomicBool>,
    enabled: bool,
) -> OverlayStatePayload {
    click_through.store(enabled, Ordering::SeqCst);
    let app_for_ui = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(win) = app_for_ui.get_webview_window("main") {
            let _ = win.set_ignore_cursor_events(enabled);
            if let Ok(hwnd) = win.hwnd() {
                sync_win32_click_through(hwnd.0 as *mut c_void, enabled);
            }
        }
    });
    let payload = OverlayStatePayload {
        click_through: enabled,
        game_focused: game_focused.load(Ordering::Relaxed),
        pinned: pinned.load(Ordering::Relaxed),
    };
    let _ = app.emit("overlay_state", payload.clone());
    payload
}

/// 覆盖层控制器退出句柄（退出应用时反注册热键并停止轮询线程）。
pub struct OverlayControllerHandle {
    stop: Arc<AtomicBool>,
    hotkey_tid: Arc<AtomicU32>,
}

impl OverlayControllerHandle {
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let tid = self.hotkey_tid.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
    }
}

pub fn spawn_overlay_controller(
    app: AppHandle,
    window: WebviewWindow,
    click_through: Arc<AtomicBool>,
    pinned: Arc<AtomicBool>,
    game_focused: Arc<AtomicBool>,
) -> Option<OverlayControllerHandle> {
    let my_hwnd_val = match window.hwnd() {
        Ok(h) => h.0 as isize,
        Err(_) => return None,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let hotkey_tid = Arc::new(AtomicU32::new(0));

    // 线程 1：独立全局热键监听（仅注册 Alt+F8，不抢占游戏裸 F8 快捷栏）
    let app_hk = app.clone();
    let ct_hk = click_through.clone();
    let gf_hk = game_focused.clone();
    let pin_hk = pinned.clone();
    let stop_hk = stop.clone();
    let tid_hk = hotkey_tid.clone();
    thread::spawn(move || unsafe {
        let tid = GetCurrentThreadId();
        tid_hk.store(tid, Ordering::SeqCst);

        let ok_alt_f8 = RegisterHotKey(
            std::ptr::null_mut(),
            HOTKEY_ID_ALT_F8,
            MOD_ALT | MOD_NOREPEAT,
            VK_F8,
        ) != 0;

        if ok_alt_f8 {
            let mut msg: Msg = std::mem::zeroed();
            while !stop_hk.load(Ordering::Relaxed)
                && GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0
            {
                if msg.message == WM_HOTKEY && msg.w_param == HOTKEY_ID_ALT_F8 as usize {
                    let next = !ct_hk.load(Ordering::SeqCst);
                    apply_click_through(&app_hk, &ct_hk, &gf_hk, &pin_hk, next);
                }
            }
            let _ = UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID_ALT_F8);
        } else {
            // 若 Alt+F8 也被其他软件占用，降级为仅检测高位 0x8000 的组合键上升沿（彻底弃用不可靠的 0x0001）
            let mut last_down = false;
            while !stop_hk.load(Ordering::Relaxed) {
                let alt_down = (GetAsyncKeyState(VK_MENU) as u16 & 0x8000) != 0;
                let f8_down = (GetAsyncKeyState(VK_F8 as i32) as u16 & 0x8000) != 0;
                let down = alt_down && f8_down;
                if down && !last_down {
                    let next = !ct_hk.load(Ordering::SeqCst);
                    apply_click_through(&app_hk, &ct_hk, &gf_hk, &pin_hk, next);
                }
                last_down = down;
                thread::sleep(Duration::from_millis(25));
            }
        }
    });

    // 线程 2：智能跟随游戏前景置顶（无焦点，不抢操作；切出游戏自动取消置顶允许遮挡）
    let stop_top = stop.clone();
    thread::spawn(move || {
        let my_hwnd = my_hwnd_val as *mut c_void;
        let mut last_topmost: Option<bool> = None;
        let mut last_game_focused = false;

        while !stop_top.load(Ordering::Relaxed) {
            let fg = unsafe { GetForegroundWindow() };
            let is_game = is_game_window(fg);
            let is_self = fg == my_hwnd;
            let is_pinned = pinned.load(Ordering::Relaxed);

            if is_game != last_game_focused {
                last_game_focused = is_game;
                game_focused.store(is_game, Ordering::Relaxed);
                let payload = OverlayStatePayload {
                    click_through: click_through.load(Ordering::Relaxed),
                    game_focused: is_game,
                    pinned: is_pinned,
                };
                let _ = app.emit("overlay_state", payload);
            }

            let is_minimized = unsafe { IsIconic(my_hwnd) != 0 };
            if !is_minimized {
                let should_topmost =
                    is_pinned || is_game || (is_self && last_topmost == Some(true));
                if last_topmost != Some(should_topmost) {
                    set_topmost_no_activate(my_hwnd, should_topmost);
                    last_topmost = Some(should_topmost);
                }
            }

            thread::sleep(Duration::from_millis(150));
        }
    });

    Some(OverlayControllerHandle { stop, hotkey_tid })
}
