//! Windows 发送侧：检测资源管理器复制的文件（`#[cfg(windows)]`）。
//!
//! 资源管理器复制文件会放 `CF_HDROP`。先用 `GetClipboardSequenceNumber` 判断剪贴板
//! 有没有变、`IsClipboardFormatAvailable` 判断有没有文件——这两个都不用打开剪贴板，
//! 只有确实是新的文件复制时才 `OpenClipboard` 读列表，尽量少跟别的程序抢剪贴板。
//!
//! 我们自己放上去的 Linux 文件 offer 只有 `FileGroupDescriptorW`/`FileContents`，
//! 不含 `CF_HDROP`，所以不会被这里当成本机复制再发回去。

use std::path::PathBuf;
use windows::Win32::System::DataExchange::{GetClipboardSequenceNumber, IsClipboardFormatAvailable};
use windows::Win32::System::Ole::CF_HDROP;

pub enum Probe {
    /// 剪贴板里是文件列表
    Files(Vec<PathBuf>),
    /// 剪贴板里不是文件
    NotFiles,
    /// 剪贴板正被别的程序占着，下次再试
    Busy,
}

/// 剪贴板序号：内容每变一次就加一（不用打开剪贴板）。
pub fn clipboard_seq() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn probe_clipboard_files() -> Probe {
    if unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32) }.is_err() {
        return Probe::NotFiles;
    }
    let mut clip = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(_) => return Probe::Busy,
    };
    match clip.get().file_list() {
        Ok(list) if !list.is_empty() => Probe::Files(list),
        Ok(_) => Probe::NotFiles,
        Err(arboard::Error::ClipboardOccupied) => Probe::Busy,
        Err(_) => Probe::NotFiles,
    }
}
