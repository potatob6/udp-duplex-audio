//! Windows 全局热键（RegisterHotKey + 线程消息循环）。
//!
//! 热键注册在独立线程上，`WM_HOTKEY` 由该线程的消息循环接收并切换
//! [`GlobalHotkeys`] 里的原子标志；音频线程只读取标志，不做任何窗口操作。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, SendInput, UnregisterHotKey, HOT_KEY_MODIFIERS, INPUT, INPUT_KEYBOARD,
    KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, TranslateMessage, MSG, PM_NOREMOVE, WM_HOTKEY,
};

use crate::{log, logerr};

const ID_MUTE_MIC: i32 = 1;
const ID_MUTE_SPEAKER: i32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hotkey {
    /// 已包含 `MOD_NOREPEAT`。
    pub modifiers: u32,
    pub vk: u32,
    /// 规范化后的显示文本，例如 `Ctrl+Alt+M`。
    pub display: String,
}

pub struct GlobalHotkeys {
    pub mute_mic: Arc<AtomicBool>,
    pub mute_speaker: Arc<AtomicBool>,
}

/// 解析 `F9`、`Ctrl+Alt+M` 之类的热键文本。
pub fn parse(text: &str) -> Result<Hotkey, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("热键为空".to_string());
    }

    let mut mods = MOD_NOREPEAT.0;
    let mut key: Option<&str> = None;
    for part in text.split('+') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("热键格式错误：{text}"));
        }
        match token.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL.0,
            "alt" => mods |= MOD_ALT.0,
            "shift" => mods |= MOD_SHIFT.0,
            "win" | "windows" | "super" | "meta" => mods |= MOD_WIN.0,
            _ => {
                if key.is_some() {
                    return Err(format!("热键只能有一个主键：{text}"));
                }
                key = Some(token);
            }
        }
    }

    let key = key.ok_or_else(|| format!("热键缺少主键：{text}"))?;
    let vk = key_to_vk(key).ok_or_else(|| format!("不支持的热键主键：{key}"))?;

    let mut names: Vec<String> = Vec::new();
    if mods & MOD_CONTROL.0 != 0 {
        names.push("Ctrl".to_string());
    }
    if mods & MOD_ALT.0 != 0 {
        names.push("Alt".to_string());
    }
    if mods & MOD_SHIFT.0 != 0 {
        names.push("Shift".to_string());
    }
    if mods & MOD_WIN.0 != 0 {
        names.push("Win".to_string());
    }
    names.push(key.to_ascii_uppercase());
    let display = names.join("+");

    Ok(Hotkey {
        modifiers: mods,
        vk,
        display,
    })
}

fn key_to_vk(name: &str) -> Option<u32> {
    let upper = name.to_ascii_uppercase();

    if let Some(rest) = upper.strip_prefix('F') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = rest.parse::<u32>() {
                if (1..=24).contains(&n) {
                    return Some(0x70 + n - 1);
                }
            }
        }
    }

    if upper.chars().count() == 1 {
        let ch = upper.chars().next().unwrap();
        if ch.is_ascii_alphanumeric() {
            return Some(ch as u32);
        }
    }

    let vk = match upper.as_str() {
        "SPACE" => 0x20,
        "TAB" => 0x09,
        "ENTER" | "RETURN" => 0x0D,
        "ESC" | "ESCAPE" => 0x1B,
        "BACKSPACE" | "BACK" => 0x08,
        "DELETE" | "DEL" => 0x2E,
        "INSERT" | "INS" => 0x2D,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" | "PGUP" => 0x21,
        "PAGEDOWN" | "PGDN" => 0x22,
        "LEFT" => 0x25,
        "UP" => 0x26,
        "RIGHT" => 0x27,
        "DOWN" => 0x28,
        "PAUSE" => 0x13,
        "PRINTSCREEN" | "PRTSC" => 0x2C,
        "MINUS" => 0xBD,
        "EQUAL" | "PLUS" => 0xBB,
        "COMMA" => 0xBC,
        "PERIOD" => 0xBE,
        "SLASH" => 0xBF,
        "SEMICOLON" => 0xBA,
        "QUOTE" => 0xDE,
        "LBRACKET" => 0xDB,
        "RBRACKET" => 0xDD,
        "BACKSLASH" => 0xDC,
        "BACKQUOTE" => 0xC0,
        "NUMPAD0" => 0x60,
        "NUMPAD1" => 0x61,
        "NUMPAD2" => 0x62,
        "NUMPAD3" => 0x63,
        "NUMPAD4" => 0x64,
        "NUMPAD5" => 0x65,
        "NUMPAD6" => 0x66,
        "NUMPAD7" => 0x67,
        "NUMPAD8" => 0x68,
        "NUMPAD9" => 0x69,
        _ => return None,
    };
    Some(vk)
}

/// 注册两个全局热键并返回可被音频线程读取的开关。
///
/// 注册失败（例如热键已被别的程序占用）只打印警告，不影响音频传输。
/// `on_mic_toggle` 在每次麦克风屏蔽状态变化后调用（true=已屏蔽）。
pub fn spawn<F>(mute_mic_key: Hotkey, mute_speaker_key: Hotkey, on_mic_toggle: F) -> GlobalHotkeys
where
    F: Fn(bool) + Send + 'static,
{
    let mute_mic = Arc::new(AtomicBool::new(false));
    let mute_speaker = Arc::new(AtomicBool::new(false));
    let mic_for_thread = mute_mic.clone();
    let speaker_for_thread = mute_speaker.clone();

    let result = thread::Builder::new()
        .name("global-hotkeys".to_string())
        .spawn(move || {
            run_hotkey_loop(
                mute_mic_key,
                mute_speaker_key,
                mic_for_thread,
                speaker_for_thread,
                on_mic_toggle,
            )
        });
    if let Err(err) = result {
        logerr!("无法启动全局热键线程：{err}");
    }

    GlobalHotkeys {
        mute_mic,
        mute_speaker,
    }
}

fn run_hotkey_loop<F>(
    mic_key: Hotkey,
    speaker_key: Hotkey,
    mute_mic: Arc<AtomicBool>,
    mute_speaker: Arc<AtomicBool>,
    on_mic_toggle: F,
) where
    F: Fn(bool),
{
    // 先强制创建本线程的消息队列。RegisterHotKey(hwnd=NULL) 依赖该队列投递
    // WM_HOTKEY；如果等到 GetMessageW 才创建，可能收不到消息。
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }

    let mic_ok = unsafe {
        RegisterHotKey(
            None,
            ID_MUTE_MIC,
            HOT_KEY_MODIFIERS(mic_key.modifiers),
            mic_key.vk,
        )
    }
    .is_ok();
    let speaker_ok = unsafe {
        RegisterHotKey(
            None,
            ID_MUTE_SPEAKER,
            HOT_KEY_MODIFIERS(speaker_key.modifiers),
            speaker_key.vk,
        )
    }
    .is_ok();

    if mic_ok {
        log!(
            "全局热键已注册：{} 切换麦克风发送静音",
            mic_key.display
        );
    } else {
        logerr!(
            "热键 {} 注册失败（可能被其它程序占用），麦克风屏蔽功能不可用",
            mic_key.display
        );
    }
    if speaker_ok {
        log!(
            "全局热键已注册：{} 切换扬声器静音",
            speaker_key.display
        );
    } else {
        logerr!(
            "热键 {} 注册失败（可能被其它程序占用），扬声器屏蔽功能不可用",
            speaker_key.display
        );
    }
    if !mic_ok && !speaker_ok {
        return;
    }

    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == -1 {
            logerr!("全局热键消息循环失败");
            break;
        }
        if ret.0 == 0 {
            break;
        }
        if msg.message == WM_HOTKEY {
            let id = (msg.wParam.0 & 0xFFFF) as i32;
            match id {
                ID_MUTE_MIC if mic_ok => {
                    let muted = !mute_mic.load(Ordering::Relaxed);
                    mute_mic.store(muted, Ordering::Relaxed);
                    on_mic_toggle(muted);
                    if muted {
                        log!("麦克风发送：已屏蔽（继续发送静音包）");
                    } else {
                        log!("麦克风发送：已恢复");
                    }
                }
                ID_MUTE_SPEAKER if speaker_ok => {
                    let muted = !mute_speaker.load(Ordering::Relaxed);
                    mute_speaker.store(muted, Ordering::Relaxed);
                    if muted {
                        log!("扬声器播放：已屏蔽（仍然接收音频流）");
                    } else {
                        log!("扬声器播放：已恢复");
                    }
                }
                _ => {}
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        let _ = UnregisterHotKey(None, ID_MUTE_MIC);
        let _ = UnregisterHotKey(None, ID_MUTE_SPEAKER);
    }
}

/// 注册一组来自 `hotkeys.txt` 的额外全局热键。
///
/// 每个热键触发时调用 `on_trigger`，由 client 负责通过 TCP 发给 server。
/// 注册失败只记录警告，不影响音频和麦克风热键。
pub fn spawn_custom<F>(keys: Vec<Hotkey>, on_trigger: F)
where
    F: Fn(Hotkey) + Send + 'static,
{
    if keys.is_empty() {
        return;
    }
    let result = thread::Builder::new()
        .name("global-hotkeys-extra".to_string())
        .spawn(move || run_custom_loop(keys, on_trigger));
    if let Err(err) = result {
        logerr!("无法启动额外热键线程：{err}");
    }
}

fn run_custom_loop<F>(keys: Vec<Hotkey>, on_trigger: F)
where
    F: Fn(Hotkey),
{
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }

    let mut registered: Vec<(i32, Hotkey)> = Vec::new();
    for (index, key) in keys.into_iter().enumerate() {
        let id = 0x1000 + index as i32;
        if unsafe {
            RegisterHotKey(
                None,
                id,
                HOT_KEY_MODIFIERS(key.modifiers),
                key.vk,
            )
        }
        .is_ok()
        {
            log!("额外热键已注册：{}", key.display);
            registered.push((id, key));
        } else {
            logerr!(
                "远程热键 {} 注册失败（可能被其它程序占用）",
                key.display
            );
        }
    }
    if registered.is_empty() {
        return;
    }

    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == -1 {
            logerr!("远程热键消息循环失败");
            break;
        }
        if ret.0 == 0 {
            break;
        }
        if msg.message == WM_HOTKEY {
            let id = (msg.wParam.0 & 0xFFFF) as i32;
            if let Some((_, key)) = registered.iter().find(|(hotkey_id, _)| *hotkey_id == id) {
                on_trigger(key.clone());
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        for (id, _) in &registered {
            let _ = UnregisterHotKey(None, *id);
        }
    }
}

/// 在 server 端把热键文本转换为键盘输入，让系统把 `WM_HOTKEY` 递给
/// 本机注册了该热键的程序。
///
/// 这是注入真实键盘事件（SendInput），因此也会作用于当前焦点窗口。
pub fn inject(text: &str) -> Result<(), String> {
    let hotkey = parse(text)?;
    let mut modifiers = Vec::new();
    if hotkey.modifiers & MOD_CONTROL.0 != 0 {
        modifiers.push(VK_CONTROL);
    }
    if hotkey.modifiers & MOD_ALT.0 != 0 {
        modifiers.push(VK_MENU);
    }
    if hotkey.modifiers & MOD_SHIFT.0 != 0 {
        modifiers.push(VK_SHIFT);
    }
    if hotkey.modifiers & MOD_WIN.0 != 0 {
        modifiers.push(VK_LWIN);
    }

    let mut inputs = Vec::with_capacity(modifiers.len() * 2 + 2);
    for modifier in &modifiers {
        push_key(&mut inputs, *modifier, false);
    }
    push_key(&mut inputs, VIRTUAL_KEY(hotkey.vk as u16), false);
    push_key(&mut inputs, VIRTUAL_KEY(hotkey.vk as u16), true);
    for modifier in modifiers.iter().rev() {
        push_key(&mut inputs, *modifier, true);
    }

    let sent = unsafe {
        SendInput(
            &inputs,
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent as usize != inputs.len() {
        return Err(format!(
            "SendInput 只发送了 {sent}/{} 个键盘事件",
            inputs.len()
        ));
    }
    Ok(())
}

fn push_key(inputs: &mut Vec<INPUT>, vk: VIRTUAL_KEY, up: bool) {
    let mut input = INPUT {
        r#type: INPUT_KEYBOARD,
        ..Default::default()
    };
    input.Anonymous.ki = KEYBDINPUT {
        wVk: vk,
        wScan: 0,
        dwFlags: if up {
            KEYEVENTF_KEYUP
        } else {
            KEYBD_EVENT_FLAGS(0)
        },
        time: 0,
        dwExtraInfo: 0,
    };
    inputs.push(input);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_function_key() {
        let hk = parse("F9").unwrap();
        assert_eq!(hk.vk, 0x78);
        assert_eq!(hk.modifiers, MOD_NOREPEAT.0);
        assert_eq!(hk.display, "F9");
    }

    #[test]
    fn parses_modifiers_case_insensitively() {
        let hk = parse("ctrl + alt + m").unwrap();
        assert_eq!(hk.vk, 'M' as u32);
        assert_eq!(
            hk.modifiers,
            MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0
        );
        assert_eq!(hk.display, "Ctrl+Alt+M");
    }

    #[test]
    fn parses_named_and_numpad_keys() {
        assert_eq!(parse("Shift+F10").unwrap().vk, 0x79);
        assert_eq!(parse("PageUp").unwrap().vk, 0x21);
        assert_eq!(parse("Numpad5").unwrap().vk, 0x65);
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        assert!(parse("").is_err());
        assert!(parse("F25").is_err());
        assert!(parse("Ctrl").is_err());
        assert!(parse("Ctrl+").is_err());
        assert!(parse("Ctrl+Alt+M+N").is_err());
        assert!(parse("UnknownKey").is_err());
    }
}
