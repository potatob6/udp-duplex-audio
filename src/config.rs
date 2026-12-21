//! 只读配置文件 `config.cfg`。
//!
//! 文件位于 **client.exe 所在目录**，格式为每行一个 `key=value`：
//!
//! ```text
//! mute_mic=F9
//! mute_speaker=F10
//! ip_port=192.168.1.31:41000
//! ```
//!
//! - 空行、以 `#` 或 `;` 开头的注释行忽略；
//! - 键名不区分大小写；
//! - 值两端可以带单/双引号；
//! - 未知键、格式错误的行会记录为警告，由调用方打印；
//! - **只读**：文件不存在时返回 `Ok(None)`，绝不会创建或写入。

use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileConfig {
    pub mute_mic: Option<String>,
    pub mute_speaker: Option<String>,
    pub ip_port: Option<String>,
    pub mute_sound: Option<String>,
    pub unmute_sound: Option<String>,
    /// 可选截图热键；未配置时不注册截图功能。
    pub screenshot: Option<String>,
}

#[derive(Debug, Default)]
pub struct ParsedConfig {
    pub config: FileConfig,
    pub warnings: Vec<String>,
}

/// client.exe 同目录的 `config.cfg` 路径。
pub fn default_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径：{e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| format!("无法获取程序所在目录：{}", exe.display()))?;
    Ok(dir.join("config.cfg"))
}

/// 读取并解析指定配置文件。文件不存在时返回 `Ok(None)`。
pub fn load_from(path: &Path) -> Result<Option<ParsedConfig>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(parse(&text))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("读取配置文件 {} 失败：{err}", path.display())),
    }
}

/// 读取 client.exe 同目录的配置。
pub fn load_default() -> Result<Option<ParsedConfig>, String> {
    load_from(&default_path()?)
}

/// 纯文本解析，不接触文件系统（便于测试）。
pub fn parse(text: &str) -> ParsedConfig {
    let mut parsed = ParsedConfig::default();
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            parsed
                .warnings
                .push(format!("第 {} 行缺少 '='，已忽略：{line}", line_no + 1));
            continue;
        };
        let key = key.trim().to_lowercase();
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_string();
        if value.is_empty() {
            parsed
                .warnings
                .push(format!("第 {} 行 {key} 的值为空，已忽略", line_no + 1));
            continue;
        }
        match key.as_str() {
            "mute_mic" => set_once(
                &mut parsed.config.mute_mic,
                value,
                "mute_mic",
                line_no,
                &mut parsed.warnings,
            ),
            "mute_speaker" => set_once(
                &mut parsed.config.mute_speaker,
                value,
                "mute_speaker",
                line_no,
                &mut parsed.warnings,
            ),
            "ip_port" => set_once(
                &mut parsed.config.ip_port,
                value,
                "ip_port",
                line_no,
                &mut parsed.warnings,
            ),
            "mute_sound" => set_once(
                &mut parsed.config.mute_sound,
                value,
                "mute_sound",
                line_no,
                &mut parsed.warnings,
            ),
            "unmute_sound" => set_once(
                &mut parsed.config.unmute_sound,
                value,
                "unmute_sound",
                line_no,
                &mut parsed.warnings,
            ),
            "screenshot" => set_once(
                &mut parsed.config.screenshot,
                value,
                "screenshot",
                line_no,
                &mut parsed.warnings,
            ),
            other => parsed
                .warnings
                .push(format!("第 {} 行未知配置项 {other}，已忽略", line_no + 1)),
        }
    }
    parsed
}

fn set_once(
    slot: &mut Option<String>,
    value: String,
    key: &str,
    line_no: usize,
    warnings: &mut Vec<String>,
) {
    if slot.is_some() {
        warnings.push(format!(
            "第 {} 行 {key} 重复出现，使用后面的值",
            line_no + 1
        ));
    }
    *slot = Some(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_keys() {
        let parsed = parse(
            "# 注释\n\
             mute_mic=F9\n\
             MUTE_SPEAKER = F10 \n\
             ip_port=192.168.1.31:41000\n\
             mute_sound=sound_muted.wav\n\
             unmute_sound=sound_resumed.wav\n\
             screenshot=Alt+X\n",
        );
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.config.mute_mic.as_deref(), Some("F9"));
        assert_eq!(parsed.config.mute_speaker.as_deref(), Some("F10"));
        assert_eq!(parsed.config.ip_port.as_deref(), Some("192.168.1.31:41000"));
        assert_eq!(
            parsed.config.mute_sound.as_deref(),
            Some("sound_muted.wav")
        );
        assert_eq!(
            parsed.config.unmute_sound.as_deref(),
            Some("sound_resumed.wav")
        );
        assert_eq!(parsed.config.screenshot.as_deref(), Some("Alt+X"));
    }

    #[test]
    fn supports_quotes_comments_and_empty_values() {
        let parsed = parse(
            "; 分号注释\n\
             mute_mic = \"F9\"\n\
             mute_speaker='F10'\n\
             unknown_key=1\n\
             broken line\n\
             ip_port=\n",
        );
        assert_eq!(parsed.config.mute_mic.as_deref(), Some("F9"));
        assert_eq!(parsed.config.mute_speaker.as_deref(), Some("F10"));
        assert!(parsed.config.ip_port.is_none());
        assert_eq!(parsed.warnings.len(), 3, "应报告未知键、坏行、空值");
    }

    #[test]
    fn last_duplicate_wins_with_warning() {
        let parsed = parse("mute_mic=F9\nmute_mic=F8\n");
        assert_eq!(parsed.config.mute_mic.as_deref(), Some("F8"));
        assert_eq!(parsed.warnings.len(), 1);
    }

    #[test]
    fn missing_file_returns_none_and_is_not_created() {
        let path = std::env::temp_dir().join(format!(
            "udp-duplex-audio-missing-config-{}-{}.cfg",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let result = load_from(&path).unwrap();
        assert!(result.is_none());
        assert!(!path.exists(), "读取不存在的配置时不能创建文件");
    }
}
