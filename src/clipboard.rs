//! 剪贴板同步（client → server）。
//!
//! - client 使用 Windows 原生 `AddClipboardFormatListener` + 隐藏窗口接收
//!   `WM_CLIPBOARDUPDATE`，由系统事件驱动，**不做轮询比较**；
//! - 支持文字（`CF_UNICODETEXT`）和图像（`CF_DIB` / `CF_DIBV5`）同时同步；
//! - 通过 TCP（与 UDP 音频同一端口）发送，图像较大时也不会被 UDP 分片/丢包影响；
//! - server 收到后写入自己的剪贴板，供其它软件粘贴；
//! - client 只读剪贴板、不写磁盘；server 写的是系统剪贴板，不是文件。
//!
//! 同一台机器上同时运行 client/server 时，server 写剪贴板会再次触发 client 的
//! 事件；client 用“上次发送内容”做去重，避免无限回环。

use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowLongPtrW,
    RegisterClassW, SetWindowLongPtrW, TranslateMessage, GWLP_USERDATA, HWND_MESSAGE, MSG,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE, WNDCLASSW, WNDCLASS_STYLES,
};

use crate::{log, logerr};

/// Windows 标准剪贴板格式。数值是 Win32 API 的固定常量。
pub(crate) const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_DIBV5: u32 = 17;

const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

const MAGIC: u32 = u32::from_le_bytes(*b"CLIP");
const VERSION: u8 = 1;
const HEADER_LEN: usize = 24;
const FLAG_TEXT: u16 = 1;
const FLAG_IMAGE: u16 = 2;

/// 下一次剪贴板事件即使内容与上次相同也强制发送（截图需要）。
static FORCE_NEXT_SYNC: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardImage {
    pub format: u32,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardContent {
    pub text: Option<String>,
    pub image: Option<ClipboardImage>,
}

impl ClipboardContent {
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.image.is_none()
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(text) = &self.text {
            parts.push(format!("文字 {} 字符", text.chars().count()));
        }
        if let Some(image) = &self.image {
            let format = match image.format {
                CF_DIB => "CF_DIB",
                CF_DIBV5 => "CF_DIBV5",
                _ => "未知格式",
            };
            let size = if image.bytes.len() >= 12 {
                let width = i32::from_le_bytes(image.bytes[4..8].try_into().unwrap());
                let height = i32::from_le_bytes(image.bytes[8..12].try_into().unwrap());
                format!("{}x{}", width.abs(), height.abs())
            } else {
                "尺寸未知".to_string()
            };
            parts.push(format!(
                "图像 {} {}（{} 字节）",
                format,
                size,
                image.bytes.len()
            ));
        }
        if parts.is_empty() {
            "空内容".to_string()
        } else {
            parts.join("，")
        }
    }
}

/// 启动 client 端：剪贴板事件监听 + 到 server 的 TCP 同步线程。
pub fn spawn_client(server: SocketAddr, session: u32) {
    let latest = Arc::new(Latest::new());

    let send_latest = latest.clone();
    if let Err(err) = thread::Builder::new()
        .name("clipboard-send".to_string())
        .spawn(move || tcp_worker(server, session, send_latest))
    {
        logerr!("无法启动剪贴板发送线程：{err}");
        return;
    }

    if let Err(err) = thread::Builder::new()
        .name("clipboard-watch".to_string())
        .spawn(move || watcher_loop(latest))
    {
        logerr!("无法启动剪贴板监听线程：{err}");
    } else {
        log!("剪贴板同步已启动（client → server，事件驱动）");
    }
}

/// 启动 server 端 TCP 监听（与 UDP 音频使用同一个端口号）。
///
/// 同一个监听器同时处理剪贴板 `CLIP` 帧和远程热键 `HKEY` 帧。
pub fn spawn_tcp_server(
    listener: TcpListener,
    tx: mpsc::SyncSender<ClipboardContent>,
    session: Arc<Mutex<Option<u32>>>,
    hotkey_tx: mpsc::Sender<String>,
) {
    let _ = thread::Builder::new()
        .name("clipboard-tcp-accept".to_string())
        .spawn(move || {
            for incoming in listener.incoming() {
                match incoming {
                    Ok(stream) => {
                        let tx = tx.clone();
                        let session = session.clone();
                        let hotkey_tx = hotkey_tx.clone();
                        if let Err(err) = thread::Builder::new()
                            .name("clipboard-conn".to_string())
                            .spawn(move || {
                                handle_any_connection(stream, tx, session, hotkey_tx)
                            })
                        {
                            logerr!("无法启动 TCP 连接线程：{err}");
                        }
                    }
                    Err(err) => {
                        logerr!("TCP 接受连接失败：{err}");
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        });
}

fn handle_any_connection(
    stream: TcpStream,
    tx: mpsc::SyncSender<ClipboardContent>,
    session: Arc<Mutex<Option<u32>>>,
    hotkey_tx: mpsc::Sender<String>,
) {
    let peer = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "<未知>".to_string());
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));

    let mut magic = [0u8; 4];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match stream.peek(&mut magic) {
            Ok(n) if n >= 4 => break,
            Ok(0) => {
                logerr!("TCP 连接在帧头前关闭：{peer}");
                return;
            }
            Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(1)),
            Ok(_) => {
                logerr!("TCP 连接帧头不完整，断开 {peer}");
                return;
            }
            Err(err) => {
                logerr!("读取 TCP 帧头失败（{peer}）：{err}");
                return;
            }
        }
    }

    if u32::from_le_bytes(magic) == crate::hotkey_net::MAGIC {
        crate::hotkey_net::handle_connection(stream, session, hotkey_tx);
    } else {
        handle_connection(stream, tx, session);
    }
}

/// 启动 server 端剪贴板写入线程。只在这个线程写剪贴板，
/// 保证剪贴板所有者线程长期存活。`on_received` 用于 server 额外保存备份文件。
pub fn spawn_writer<F>(on_received: F) -> mpsc::SyncSender<ClipboardContent>
where
    F: Fn(&ClipboardContent) -> Result<(), String> + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel::<ClipboardContent>(2);
    let _ = thread::Builder::new()
        .name("clipboard-writer".to_string())
        .spawn(move || {
            while let Ok(content) = rx.recv() {
                let summary = content.summary();
                match set_clipboard(&content) {
                    Ok(()) => log!("服务器剪贴板已更新：{summary}"),
                    Err(err) => logerr!("写入服务器剪贴板失败（{summary}）：{err}"),
                }
                if let Err(err) = on_received(&content) {
                    logerr!("保存剪贴板备份失败（{summary}）：{err}");
                }
            }
        });
    tx
}

fn handle_connection(
    mut stream: TcpStream,
    tx: mpsc::SyncSender<ClipboardContent>,
    session: Arc<Mutex<Option<u32>>>,
) {
    let peer = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "<未知>".to_string());
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    log!("剪贴板 TCP 已连接：{peer}");

    loop {
        let (frame_session, content) = match read_frame(&mut stream) {
            Ok(value) => value,
            Err(_) => break,
        };
        let current = *session.lock().unwrap_or_else(|e| e.into_inner());
        if current != Some(frame_session) {
            logerr!(
                "剪贴板通道会话不匹配（连接 {:08x}，当前 {:?}），断开 {peer}",
                frame_session,
                current
            );
            break;
        }
        if tx.send(content).is_err() {
            break;
        }
    }
    log!("剪贴板 TCP 已断开：{peer}");
}

struct Latest {
    slot: Mutex<Option<ClipboardContent>>,
    cv: Condvar,
}

impl Latest {
    fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn set(&self, content: ClipboardContent) {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(content);
        self.cv.notify_one();
    }

    fn take(&self) -> ClipboardContent {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        while slot.is_none() {
            slot = self.cv.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
        slot.take().expect("slot 刚刚确认非空")
    }

    fn try_take(&self) -> Option<ClipboardContent> {
        self.slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

fn tcp_worker(server: SocketAddr, session: u32, latest: Arc<Latest>) {
    let mut last_error = String::new();

    loop {
        let mut content = latest.take();
        loop {
            match TcpStream::connect_timeout(&server, Duration::from_secs(3)) {
                Ok(mut stream) => {
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                    match send_frame(&mut stream, session, &content) {
                        Ok(()) => {
                            last_error.clear();
                            log!("剪贴板已同步到服务器：{}", content.summary());
                            break;
                        }
                        Err(err) => {
                            let message = err.to_string();
                            if message != last_error {
                                logerr!("发送剪贴板内容失败：{err}（重试中）");
                                last_error = message;
                            }
                        }
                    }
                }
                Err(err) => {
                    let message = err.to_string();
                    if message != last_error {
                        logerr!(
                            "连接服务器剪贴板端口 {server} 失败：{err}（2 秒后重试）"
                        );
                        last_error = message;
                    }
                }
            }

            thread::sleep(Duration::from_secs(2));
            if let Some(newer) = latest.try_take() {
                content = newer;
            }
        }
    }
}

/// 事件驱动的剪贴板监听线程：隐藏窗口 + `WM_CLIPBOARDUPDATE`。
fn content_fingerprint(content: &ClipboardContent) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.text.hash(&mut hasher);
    if let Some(image) = &content.image {
        image.format.hash(&mut hasher);
        image.bytes.hash(&mut hasher);
    }
    hasher.finish()
}

fn watcher_loop(latest: Arc<Latest>) {
    // 只保存内容指纹用于去重，避免把整张剪贴板图片长期留在内存里。
    let mut last: Option<u64> = None;
    let mut callback = move || match read_clipboard() {
        Ok(Some(content)) => {
            let force = FORCE_NEXT_SYNC.swap(false, Ordering::SeqCst);
            let fingerprint = content_fingerprint(&content);
            if force || last != Some(fingerprint) {
                last = Some(fingerprint);
                latest.set(content);
            }
        }
        Ok(None) => {}
        Err(err) => logerr!("读取剪贴板失败：{err}"),
    };

    // 启动时同步一次当前剪贴板；之后完全由系统事件驱动。
    callback();
    run_clipboard_listener(callback);
}

fn run_clipboard_listener<F>(callback: F)
where
    F: FnMut() + Send + 'static,
{
    unsafe {
        let module = match GetModuleHandleW(PCWSTR::null()) {
            Ok(module) => module,
            Err(err) => {
                logerr!("获取模块句柄失败，剪贴板监听不可用：{err}");
                return;
            }
        };
        let instance = HINSTANCE(module.0);
        let class_name = HSTRING::from("UdpDuplexClipboardListener");
        let class_ptr = PCWSTR(class_name.as_ptr());

        let wndclass = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_ptr,
            ..Default::default()
        };
        if RegisterClassW(&wndclass) == 0 {
            // 类可能已经注册；继续尝试创建窗口。
            logerr!("注册剪贴板监听窗口类失败（如果窗口创建也失败则禁用同步）");
        }

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_ptr,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        ) {
            Ok(hwnd) => hwnd,
            Err(err) => {
                logerr!("创建剪贴板监听窗口失败，剪贴板同步不可用：{err}");
                return;
            }
        };

        let callback_ptr =
            Box::into_raw(Box::new(Box::new(callback) as Box<dyn FnMut() + Send>));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, callback_ptr as isize);

        if let Err(err) = AddClipboardFormatListener(hwnd) {
            logerr!("注册剪贴板监听失败，剪贴板同步不可用：{err}");
            return;
        }
        log!("剪贴板监听窗口已就绪（WM_CLIPBOARDUPDATE）");

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
        if ptr != 0 {
            let callback = unsafe { &mut *(ptr as *mut Box<dyn FnMut() + Send>) };
            callback();
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn read_clipboard() -> Result<Option<ClipboardContent>, String> {
    open_clipboard()?;

    let text = read_clipboard_text();
    let image = read_clipboard_image();
    unsafe {
        let _ = CloseClipboard();
    }

    if text.is_none() && image.is_none() {
        Ok(None)
    } else {
        Ok(Some(ClipboardContent { text, image }))
    }
}

fn read_clipboard_text() -> Option<String> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_err() {
        return None;
    }
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) }.ok()?;
    let global = HGLOBAL(handle.0);
    let ptr = unsafe { GlobalLock(global) };
    if ptr.is_null() {
        return None;
    }
    let size = unsafe { GlobalSize(global) };
    let text = if size >= 2 && size <= MAX_TEXT_BYTES * 2 {
        let units = unsafe { std::slice::from_raw_parts(ptr as *const u16, size / 2) };
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]);
        if text.is_empty() {
            None
        } else if text.len() > MAX_TEXT_BYTES {
            logerr!("剪贴板文字过大（{} 字节），已跳过", text.len());
            None
        } else {
            Some(text)
        }
    } else {
        None
    };
    unsafe {
        let _ = GlobalUnlock(global);
    }
    text
}

fn read_clipboard_image() -> Option<ClipboardImage> {
    // 优先 CF_DIB（兼容性最好），没有时用 CF_DIBV5。
    let format = if unsafe { IsClipboardFormatAvailable(CF_DIB) }.is_ok() {
        CF_DIB
    } else if unsafe { IsClipboardFormatAvailable(CF_DIBV5) }.is_ok() {
        CF_DIBV5
    } else {
        return None;
    };

    let handle = unsafe { GetClipboardData(format) }.ok()?;
    let global = HGLOBAL(handle.0);
    let ptr = unsafe { GlobalLock(global) };
    if ptr.is_null() {
        return None;
    }
    let size = unsafe { GlobalSize(global) };
    let image = if size == 0 || size > MAX_IMAGE_BYTES {
        if size > MAX_IMAGE_BYTES {
            logerr!("剪贴板图像过大（{size} 字节），已跳过");
        }
        None
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) }.to_vec();
        Some(ClipboardImage { format, bytes })
    };
    unsafe {
        let _ = GlobalUnlock(global);
    }
    image
}

fn open_clipboard() -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..20 {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => return Ok(()),
            Err(err) => last = err.to_string(),
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!("打开剪贴板失败：{last}"))
}

fn set_clipboard(content: &ClipboardContent) -> Result<(), String> {
    if content.is_empty() {
        return Ok(());
    }
    open_clipboard()?;
    let result = set_clipboard_formats(content);
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

/// client 主动写入剪贴板图像（例如屏幕截图），并允许下一次同步强制发送，
/// 这样连续两次相同的截图也能到达 server。
pub fn set_clipboard_image(image: &ClipboardImage) -> Result<(), String> {
    FORCE_NEXT_SYNC.store(true, Ordering::SeqCst);
    let content = ClipboardContent {
        text: None,
        image: Some(image.clone()),
    };
    set_clipboard(&content)
}

fn set_clipboard_formats(content: &ClipboardContent) -> Result<(), String> {
    unsafe {
        EmptyClipboard().map_err(|e| format!("清空剪贴板失败：{e}"))?;
    }

    if let Some(text) = &content.text {
        if !text.is_empty() {
            let mut units: Vec<u16> = text.encode_utf16().collect();
            units.push(0);
            let bytes = unsafe {
                std::slice::from_raw_parts(units.as_ptr() as *const u8, units.len() * 2)
            };
            let global = alloc_global(bytes)?;
            if let Err(err) =
                unsafe { SetClipboardData(CF_UNICODETEXT, Some(HANDLE(global.0))) }
            {
                unsafe {
                    let _ = GlobalFree(Some(global));
                }
                return Err(format!("设置文字剪贴板失败：{err}"));
            }
        }
    }

    if let Some(image) = &content.image {
        if image.format != CF_DIB && image.format != CF_DIBV5 {
            return Err(format!("不支持的图像格式：{}", image.format));
        }
        let global = alloc_global(&image.bytes)?;
        if let Err(err) = unsafe { SetClipboardData(image.format, Some(HANDLE(global.0))) } {
            unsafe {
                let _ = GlobalFree(Some(global));
            }
            return Err(format!("设置图像剪贴板失败：{err}"));
        }
    }

    Ok(())
}

fn alloc_global(bytes: &[u8]) -> Result<HGLOBAL, String> {
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
            .map_err(|e| format!("分配剪贴板内存失败：{e}"))?;
        let ptr = GlobalLock(global);
        if ptr.is_null() {
            let _ = GlobalFree(Some(global));
            return Err("锁定剪贴板内存失败".to_string());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(global);
        Ok(global)
    }
}

fn encode_frame(session: u32, content: &ClipboardContent) -> Result<Vec<u8>, String> {
    if content.is_empty() {
        return Err("剪贴板内容为空".to_string());
    }
    let text = content.text.as_deref().unwrap_or("").as_bytes();
    let image_bytes = content.image.as_ref().map(|i| i.bytes.as_slice()).unwrap_or(&[]);
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!("文字过大：{} 字节", text.len()));
    }
    if image_bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!("图像过大：{} 字节", image_bytes.len()));
    }
    let image_format = content.image.as_ref().map(|i| i.format).unwrap_or(0);
    if image_format != 0 && image_format != CF_DIB && image_format != CF_DIBV5 {
        return Err(format!("不支持的图像格式：{image_format}"));
    }

    let mut flags = 0u16;
    if !text.is_empty() {
        flags |= FLAG_TEXT;
    }
    if !image_bytes.is_empty() {
        flags |= FLAG_IMAGE;
    }

    let mut out = Vec::with_capacity(HEADER_LEN + text.len() + image_bytes.len());
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.push(VERSION);
    out.push(0);
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&session.to_le_bytes());
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(&(image_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&image_format.to_le_bytes());
    out.extend_from_slice(text);
    out.extend_from_slice(image_bytes);
    Ok(out)
}

fn read_frame<R: Read>(reader: &mut R) -> Result<(u32, ClipboardContent), String> {
    let mut header = [0u8; HEADER_LEN];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("读取剪贴板帧头失败：{e}"))?;
    if u32::from_le_bytes(header[0..4].try_into().unwrap()) != MAGIC {
        return Err("剪贴板帧 magic 不匹配".to_string());
    }
    if header[4] != VERSION {
        return Err(format!("不支持的剪贴板协议版本：{}", header[4]));
    }
    let flags = u16::from_le_bytes([header[6], header[7]]);
    let session = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let text_len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
    let image_len = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
    let image_format = u32::from_le_bytes(header[20..24].try_into().unwrap());

    if text_len > MAX_TEXT_BYTES || image_len > MAX_IMAGE_BYTES {
        return Err("剪贴板帧长度超限".to_string());
    }
    if flags & !(FLAG_TEXT | FLAG_IMAGE) != 0 {
        return Err("剪贴板帧 flags 无效".to_string());
    }
    if (flags & FLAG_TEXT == 0) != (text_len == 0) {
        return Err("剪贴板帧文字长度与 flags 不匹配".to_string());
    }
    if (flags & FLAG_IMAGE == 0) != (image_len == 0) {
        return Err("剪贴板帧图像长度与 flags 不匹配".to_string());
    }
    if image_len > 0 && image_format != CF_DIB && image_format != CF_DIBV5 {
        return Err(format!("不支持的图像格式：{image_format}"));
    }

    let mut text_bytes = vec![0u8; text_len];
    if text_len > 0 {
        reader
            .read_exact(&mut text_bytes)
            .map_err(|e| format!("读取剪贴板文字失败：{e}"))?;
    }
    let mut image_bytes = vec![0u8; image_len];
    if image_len > 0 {
        reader
            .read_exact(&mut image_bytes)
            .map_err(|e| format!("读取剪贴板图像失败：{e}"))?;
    }

    let text = if text_len > 0 {
        Some(String::from_utf8(text_bytes).map_err(|e| format!("剪贴板文字不是 UTF-8：{e}"))?)
    } else {
        None
    };
    let image = if image_len > 0 {
        Some(ClipboardImage {
            format: image_format,
            bytes: image_bytes,
        })
    } else {
        None
    };
    Ok((session, ClipboardContent { text, image }))
}

fn send_frame(stream: &mut TcpStream, session: u32, content: &ClipboardContent) -> Result<(), String> {
    let bytes = encode_frame(session, content)?;
    stream
        .write_all(&bytes)
        .map_err(|e| format!("写入 TCP 失败：{e}"))?;
    stream
        .flush()
        .map_err(|e| format!("刷新 TCP 失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample() -> ClipboardContent {
        ClipboardContent {
            text: Some("hello 剪贴板".to_string()),
            image: Some(ClipboardImage {
                format: CF_DIB,
                bytes: vec![1, 2, 3, 4, 5],
            }),
        }
    }

    #[test]
    fn frame_roundtrip() {
        let content = sample();
        let bytes = encode_frame(0x1234_5678, &content).unwrap();
        let (session, decoded) = read_frame(&mut Cursor::new(bytes)).unwrap();
        assert_eq!(session, 0x1234_5678);
        assert_eq!(decoded, content);
    }

    #[test]
    fn text_only_frame_roundtrip() {
        let content = ClipboardContent {
            text: Some("只有文字".to_string()),
            image: None,
        };
        let bytes = encode_frame(1, &content).unwrap();
        let (_, decoded) = read_frame(&mut Cursor::new(bytes)).unwrap();
        assert_eq!(decoded, content);
    }

    #[test]
    fn rejects_corrupt_frame() {
        let content = sample();
        let mut bytes = encode_frame(1, &content).unwrap();
        bytes[0] = 0;
        assert!(read_frame(&mut Cursor::new(bytes)).is_err());

        let bytes = encode_frame(1, &content).unwrap();
        assert!(read_frame(&mut Cursor::new(&bytes[..HEADER_LEN])).is_err());
        assert!(read_frame(&mut Cursor::new(Vec::<u8>::new())).is_err());
    }

    #[test]
    fn rejects_empty_content() {
        assert!(encode_frame(1, &ClipboardContent { text: None, image: None }).is_err());
    }

    #[test]
    fn summary_mentions_text_and_image() {
        let summary = sample().summary();
        assert!(summary.contains("文字"));
        assert!(summary.contains("图像"));
    }
}
