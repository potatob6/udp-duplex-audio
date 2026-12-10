//! client 的系统托盘 UI。
//!
//! client 以 Windows GUI 子系统启动，不显示控制台窗口。本模块创建隐藏窗口、
//! 托盘图标和右键菜单：
//!
//! - “显示信息”：显示一个只读文本窗口，内容来自 [`crate::logging`] 的内存日志；
//! - “退出”：删除托盘图标并结束整个进程。
//!
//! 托盘和日志全部在内存中，不写任何文件。

use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW, KillTimer,
    LoadIconW, MessageBoxW, MoveWindow, PostMessageW, PostQuitMessage, RegisterClassW,
    SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    TrackPopupMenu, TranslateMessage, CW_USEDEFAULT, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY,
    GWLP_USERDATA, HICON, IDI_APPLICATION, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MF_SEPARATOR,
    MF_STRING, SB_BOTTOM, SW_HIDE, SW_SHOW, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE,
    WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WM_SIZE,
    WM_TIMER, WM_VSCROLL, WNDCLASSW, WS_CHILD, WS_EX_APPWINDOW, WS_EX_CLIENTEDGE,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE, WS_VSCROLL, WINDOW_EX_STYLE, WINDOW_STYLE,
};

use crate::logerr;

const TRAY_CLASS: &str = "UdpDuplexClientTray";
const INFO_CLASS: &str = "UdpDuplexClientInfo";
const TRAY_TITLE: &str = "udp-duplex-audio client";
const INFO_TITLE: &str = "udp-duplex-audio client 信息";
const WM_TRAY: u32 = WM_APP + 1;
const MENU_INFO: usize = 1;
const MENU_EXIT: usize = 2;
const INFO_TIMER: usize = 1;

/// 弹出一个普通信息/错误对话框（用于启动失败、--help、--list-devices）。
pub fn message_box(title: &str, text: &str, error: bool) {
    let title = HSTRING::from(title);
    let text = HSTRING::from(text);
    let flags = if error {
        MB_OK | MB_ICONERROR
    } else {
        MB_OK | MB_ICONINFORMATION
    };
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            flags,
        );
    }
}

/// 启动托盘线程，并等待窗口/图标初始化完成。
pub fn spawn() -> Result<(), String> {
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    thread::Builder::new()
        .name("tray-ui".to_string())
        .spawn(move || {
            if let Err(err) = run_tray(&tx) {
                logerr!("系统托盘启动失败：{err}");
                let _ = tx.send(Err(err));
            }
        })
        .map_err(|e| format!("无法创建托盘线程：{e}"))?;

    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(_) => Err("系统托盘初始化超时".to_string()),
    }
}

fn run_tray(tx: &mpsc::Sender<Result<(), String>>) -> Result<(), String> {
    unsafe {
        let module = GetModuleHandleW(PCWSTR::null())
            .map_err(|e| format!("获取模块句柄失败：{e}"))?;
        let instance = HINSTANCE(module.0);

        let tray = create_tray_window(instance)?;
        let info = match create_info_window(instance) {
            Ok(info) => info,
            Err(err) => {
                let _ = DestroyWindow(tray);
                return Err(err);
            }
        };
        let nid = match create_tray_icon(tray) {
            Ok(nid) => nid,
            Err(err) => {
                let _ = DestroyWindow(info);
                let _ = DestroyWindow(tray);
                return Err(err);
            }
        };

        let state = Box::new(TrayState { nid, info });
        SetWindowLongPtrW(tray, GWLP_USERDATA, Box::into_raw(state) as isize);

        crate::log!("系统托盘已就绪（右键图标：显示信息 / 退出）");
        let _ = tx.send(Ok(()));

        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // 托盘菜单“退出”会走这里；结束整个进程。
        std::process::exit(0);
    }
}

struct TrayState {
    nid: NOTIFYICONDATAW,
    info: HWND,
}

struct InfoState {
    edit: HWND,
    last_text: String,
}

fn create_tray_window(instance: HINSTANCE) -> Result<HWND, String> {
    let class = HSTRING::from(TRAY_CLASS);
    register_class(&class, tray_wndproc, instance)?;
    let title = HSTRING::from(TRAY_TITLE);
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(|e| format!("创建托盘窗口失败：{e}"))
    }
}

fn create_info_window(instance: HINSTANCE) -> Result<HWND, String> {
    let class = HSTRING::from(INFO_CLASS);
    register_class(&class, info_wndproc, instance)?;
    let title = HSTRING::from(INFO_TITLE);

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            900,
            600,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(|e| format!("创建信息窗口失败：{e}"))?
    };

    let edit_class = HSTRING::from("EDIT");
    let edit = unsafe {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            PCWSTR(edit_class.as_ptr()),
            PCWSTR::null(),
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_READONLY) as u32),
            0,
            0,
            0,
            0,
            Some(hwnd),
            None,
            Some(instance),
            None,
        )
        .map_err(|e| format!("创建信息文本框失败：{e}"))?
    };

    let state = Box::new(InfoState {
        edit,
        last_text: String::new(),
    });
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        resize_info(hwnd);
    }
    Ok(hwnd)
}

fn register_class(
    name: &HSTRING,
    proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    instance: HINSTANCE,
) -> Result<(), String> {
    let wndclass = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: instance,
        lpszClassName: PCWSTR(name.as_ptr()),
        ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&wndclass) };
    if atom == 0 {
        return Err(format!(
            "注册窗口类 {name:?} 失败：{}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn create_tray_icon(hwnd: HWND) -> Result<NOTIFYICONDATAW, String> {
    let icon: HICON = unsafe { LoadIconW(None, IDI_APPLICATION) }
        .map_err(|e| format!("加载托盘图标失败：{e}"))?;

    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = icon;
    let tip: Vec<u16> = TRAY_TITLE.encode_utf16().collect();
    let take = tip.len().min(nid.szTip.len() - 1);
    nid.szTip[..take].copy_from_slice(&tip[..take]);

    if !unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
        return Err(format!(
            "Shell_NotifyIconW(NIM_ADD) 失败：{}",
            io::Error::last_os_error()
        ));
    }
    Ok(nid)
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY => {
            let event = (lparam.0 as u32) & 0xFFFF;
            match event {
                WM_RBUTTONUP | WM_CONTEXTMENU => unsafe { show_menu(hwnd) },
                WM_LBUTTONDBLCLK => unsafe { show_info(hwnd) },
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as usize;
            match id {
                MENU_INFO => unsafe { show_info(hwnd) },
                MENU_EXIT => unsafe { exit_app(hwnd) },
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            if ptr != 0 {
                unsafe {
                    drop(Box::from_raw(ptr as *mut TrayState));
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn tray_state(hwnd: HWND) -> Option<&'static mut TrayState> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        None
    } else {
        Some(unsafe { &mut *(ptr as *mut TrayState) })
    }
}

unsafe fn show_menu(hwnd: HWND) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let info_label = HSTRING::from("显示信息");
    let exit_label = HSTRING::from("退出");
    let _ = unsafe {
        AppendMenuW(
            menu,
            MF_STRING,
            MENU_INFO,
            PCWSTR(info_label.as_ptr()),
        )
    };
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
    let _ = unsafe {
        AppendMenuW(
            menu,
            MF_STRING,
            MENU_EXIT,
            PCWSTR(exit_label.as_ptr()),
        )
    };

    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let command = unsafe {
        TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        )
    }
    .0 as usize;
    let _ = unsafe { DestroyMenu(menu) };
    // 让菜单在点击别处时正确关闭。
    let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };

    match command {
        MENU_INFO => unsafe { show_info(hwnd) },
        MENU_EXIT => unsafe { exit_app(hwnd) },
        _ => {}
    }
}

unsafe fn show_info(hwnd: HWND) {
    let Some(state) = (unsafe { tray_state(hwnd) }) else {
        return;
    };
    if state.info.0.is_null() {
        return;
    }
    unsafe {
        let _ = ShowWindow(state.info, SW_SHOW);
        let _ = SetForegroundWindow(state.info);
        refresh_info(state.info);
        SetTimer(Some(state.info), INFO_TIMER, 500, None);
    }
}

unsafe fn exit_app(hwnd: HWND) {
    if let Some(state) = unsafe { tray_state(hwnd) } {
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &state.nid) };
        let _ = unsafe { DestroyWindow(state.info) };
    }
    let _ = unsafe { DestroyWindow(hwnd) };
}

unsafe extern "system" fn info_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SIZE => {
            unsafe { resize_info(hwnd) };
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = KillTimer(Some(hwnd), INFO_TIMER);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            unsafe { refresh_info(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            if ptr != 0 {
                unsafe {
                    drop(Box::from_raw(ptr as *mut InfoState));
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn resize_info(hwnd: HWND) {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        return;
    }
    let state = unsafe { &*(ptr as *const InfoState) };
    let mut rect = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
        let _ = unsafe {
            MoveWindow(
                state.edit,
                0,
                0,
                rect.right - rect.left,
                rect.bottom - rect.top,
                true,
            )
        };
    }
}

unsafe fn refresh_info(hwnd: HWND) {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        return;
    }
    let state = unsafe { &mut *(ptr as *mut InfoState) };
    let text = crate::logging::text();
    if text == state.last_text {
        return;
    }
    state.last_text = text.clone();
    // Win32 多行 EDIT 控件需要 CRLF 才会真正换行；日志内部只用 \n。
    let display = to_edit_text(&text);
    let wide: Vec<u16> = display
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let _ = unsafe { SetWindowTextW(state.edit, PCWSTR(wide.as_ptr())) };
    let _ = unsafe {
        SendMessageW(
            state.edit,
            WM_VSCROLL,
            Some(WPARAM(SB_BOTTOM.0 as usize)),
            Some(LPARAM(0)),
        )
    };
}

/// 把日志里的 LF 统一转成 Win32 EDIT 控件需要的 CRLF，同时避免重复 CR。
fn to_edit_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.matches('\n').count());
    let mut prev_cr = false;
    for ch in text.chars() {
        match ch {
            '\r' => {
                out.push('\r');
                prev_cr = true;
            }
            '\n' => {
                if !prev_cr {
                    out.push('\r');
                }
                out.push('\n');
                prev_cr = false;
            }
            _ => {
                out.push(ch);
                prev_cr = false;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::to_edit_text;

    #[test]
    fn edit_text_uses_crlf() {
        assert_eq!(to_edit_text("a\nb"), "a\r\nb");
        assert_eq!(to_edit_text("a\r\nb"), "a\r\nb");
        assert_eq!(to_edit_text("a\rb"), "a\rb");
        assert_eq!(to_edit_text("a\n\nb\n"), "a\r\n\r\nb\r\n");
    }
}
