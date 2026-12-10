//! 日志输出。
//!
//! server 保持原来的控制台输出；client 是 GUI 程序（无控制台），启动时调用
//! [`init`] 把日志保存到内存，系统托盘的“显示信息”窗口读取这些日志。
//!
//! 内存日志有行数上限，不写任何文件。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

pub struct MemoryLog {
    lines: Mutex<VecDeque<String>>,
    capacity: usize,
}

static MEMORY: OnceLock<Arc<MemoryLog>> = OnceLock::new();

/// 启用内存日志并返回句柄。重复调用会返回已有实例。
pub fn init(capacity: usize) -> Arc<MemoryLog> {
    MEMORY
        .get_or_init(|| {
            Arc::new(MemoryLog {
                lines: Mutex::new(VecDeque::with_capacity(capacity.max(1))),
                capacity: capacity.max(1),
            })
        })
        .clone()
}

impl MemoryLog {
    fn push(&self, line: String) {
        let mut lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        if lines.len() >= self.capacity {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    pub fn text(&self) -> String {
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

/// 当前内存日志文本；未启用时返回空字符串。
pub fn text() -> String {
    MEMORY.get().map(|log| log.text()).unwrap_or_default()
}

/// 由 `log!` / `logerr!` 宏调用。启用内存日志时不写控制台。
pub fn emit(error: bool, line: String) {
    if let Some(log) = MEMORY.get() {
        log.push(line);
    } else if error {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_log_captures_lines() {
        init(16);
        emit(false, "hello-log-test".to_string());
        assert!(text().contains("hello-log-test"));
    }
}
