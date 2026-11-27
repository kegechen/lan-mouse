//! 剪贴板条目（文字 / 图片）与本机剪贴板读写入口。
//!
//! 图片的编解码与平台细节在 [`crate::clipboard_image`]；这里负责「这次该读文字还是图片、
//! 剪贴板到底变没变」。

use crate::clipboard_image::ImageItem;

// ===========================================================================
// ClipboardItem — 扩展点：添加新类型在此 enum 加 variant
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardItem {
    Text(String),
    /// PNG + 像素 hash
    Image(ImageItem),
}

impl ClipboardItem {
    pub fn type_byte(&self) -> u8 {
        match self {
            ClipboardItem::Text(_) => 0x01,
            ClipboardItem::Image(_) => 0x02,
        }
    }

    pub fn payload(&self) -> &[u8] {
        match self {
            ClipboardItem::Text(s) => s.as_bytes(),
            ClipboardItem::Image(img) => &img.png,
        }
    }

    /// 解析文本帧。图片帧（0x02）要解码，耗 CPU，由调用方放到阻塞线程里走
    /// [`crate::clipboard_image::apply_incoming`]。
    pub fn from_frame(type_byte: u8, payload: Vec<u8>) -> Result<Self, String> {
        match type_byte {
            0x01 => String::from_utf8(payload)
                .map(ClipboardItem::Text)
                .map_err(|e| format!("invalid utf-8 text: {e}")),
            other => Err(format!("unknown frame type 0x{other:02x}")),
        }
    }

    /// 换行统一成 LF（线上传输与 hash 都用这个形态）。
    ///
    /// Windows 剪贴板文本是 CRLF，原样写进 Linux 后粘到终端里 `\r` 会被当成多余的回车、
    /// 编辑器里显示 `^M`；反过来 LF 写进 Windows，老式 Win32 编辑框会把多行挤成一行。
    /// 约定：Windows 读本地剪贴板与两端收到的文本都先过这里，Windows 写本地时再转回 CRLF。
    /// 收到的文本先规范化再算 hash，echo 去重才对得上本地读回来的形态。
    pub fn canonical(self) -> Self {
        match self {
            ClipboardItem::Text(s) if s.contains("\r\n") => {
                ClipboardItem::Text(s.replace("\r\n", "\n"))
            }
            other => other,
        }
    }

    /// 防 echo 用的内容 hash。文字：FNV-1a 64-bit；图片：像素 hash（PNG 字节在两端
    /// 会被重新编码，按字节比对不上）。
    pub fn hash(&self) -> u64 {
        match self {
            ClipboardItem::Text(_) => {
                let mut h = 0xcbf29ce484222325u64;
                h ^= self.type_byte() as u64;
                h = h.wrapping_mul(0x100000001b3);
                for &b in self.payload() {
                    h ^= b as u64;
                    h = h.wrapping_mul(0x100000001b3);
                }
                h
            }
            ClipboardItem::Image(img) => img.hash,
        }
    }
}

/// 读一次本机剪贴板的结果。
#[derive(Debug)]
pub enum LocalRead {
    /// 剪贴板里是文字或图片
    Item(ClipboardItem),
    /// 跟上次读的是同一份内容（或剪贴板暂时被占用、读失败，下轮再试）：什么都不用做
    Unchanged,
    /// 空 / 文件 / 不支持的格式
    Empty,
}

// ===========================================================================
// 平台层：Windows
// ===========================================================================

#[cfg(windows)]
enum TextRead {
    Text(String),
    NoText,
    Busy,
}

#[cfg(windows)]
fn read_text() -> TextRead {
    // arboard get_text 在 Win32 上用 OpenClipboard + GetClipboardData
    let mut clip = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(_) => return TextRead::Busy,
    };
    match clip.get_text() {
        Ok(text) if !text.is_empty() => TextRead::Text(text),
        Err(arboard::Error::ClipboardOccupied) => TextRead::Busy,
        _ => TextRead::NoText,
    }
}

/// 本机剪贴板读取器（带状态：记住图片上次是在哪个剪贴板序号读的，没变就不重读）。
#[cfg(windows)]
pub struct LocalClipboard {
    image_seq: Option<u32>,
}

#[cfg(windows)]
impl Default for LocalClipboard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl LocalClipboard {
    pub fn new() -> Self {
        Self { image_seq: None }
    }

    /// 文字优先：Word/Excel 复制文字时会顺带放一份位图渲染，不能把它当成图片发出去。
    /// 没有文字时才看位图；同一个剪贴板序号只读一次（解码 + 编码 PNG 不便宜）。
    pub fn read(&mut self) -> LocalRead {
        use crate::clipboard_image::{has_image_format, read_image, Probe};
        match read_text() {
            TextRead::Text(s) => {
                self.image_seq = None;
                return LocalRead::Item(ClipboardItem::Text(s).canonical());
            }
            TextRead::Busy => return LocalRead::Unchanged,
            TextRead::NoText => {}
        }
        let seq = crate::file::detect_win::clipboard_seq();
        if self.image_seq == Some(seq) {
            return LocalRead::Unchanged;
        }
        if !has_image_format() {
            self.image_seq = Some(seq);
            return LocalRead::Empty;
        }
        match read_image() {
            Probe::Busy => LocalRead::Unchanged,
            Probe::NotImage => {
                self.image_seq = Some(seq);
                LocalRead::Empty
            }
            Probe::Image(img) => {
                self.image_seq = Some(seq);
                LocalRead::Item(ClipboardItem::Image(img))
            }
        }
    }
}

#[cfg(windows)]
pub fn write_local_clipboard(item: &ClipboardItem) -> Result<(), String> {
    match item {
        // item 已是 canonical（LF），转回 Windows 的 CRLF
        ClipboardItem::Text(s) => {
            let mut clip = arboard::Clipboard::new().map_err(|e| e.to_string())?;
            clip.set_text(s.replace('\n', "\r\n"))
                .map_err(|e| e.to_string())
        }
        ClipboardItem::Image(img) => crate::clipboard_image::write_local(img, None),
    }
}

// ===========================================================================
// 平台层：Linux
// ===========================================================================

#[cfg(unix)]
pub fn unix_try_read(cmd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Wayland 剪贴板里按优先级挑的文本类型（GTK / Qt / Xwayland 桥接各自提供的名字不同）
#[cfg(unix)]
const WAYLAND_TEXT_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

/// 当前 Wayland 剪贴板提供的 MIME 类型；剪贴板为空 / 不是 Wayland 会话 / wl-paste 不可用时 `None`
#[cfg(unix)]
pub fn wayland_clipboard_types() -> Option<Vec<String>> {
    std::env::var_os("WAYLAND_DISPLAY")?;
    let types = unix_try_read("wl-paste", &["--list-types"])?;
    Some(types.lines().map(|l| l.trim().to_string()).collect())
}

/// 本机剪贴板读取器。文字每轮都读（便宜）；图片只在 data-control 报告剪贴板变了之后才读，
/// 读到的 PNG 跟上次一字不差时也不再解码。
#[cfg(unix)]
pub struct LocalClipboard {
    watch: Option<crate::wl_watch::SelectionWatch>,
    /// 上次读图时的剪贴板变化计数（监听不可用时为 `None`，每轮都读）
    image_seq: Option<u64>,
    /// 上次读到的 PNG 原始字节 hash
    last_raw: Option<u64>,
}

#[cfg(unix)]
impl Default for LocalClipboard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
impl LocalClipboard {
    pub fn new() -> Self {
        let watch = std::env::var_os("WAYLAND_DISPLAY").map(|_| crate::wl_watch::SelectionWatch::spawn());
        Self {
            watch,
            image_seq: None,
            last_raw: None,
        }
    }

    /// 剪贴板换成了文字/文件/空：忘掉图片记录，之后再复制同一张图也要重新同步。
    fn not_image(&mut self, r: LocalRead) -> LocalRead {
        self.image_seq = None;
        self.last_raw = None;
        r
    }

    pub fn read(&mut self) -> LocalRead {
        use crate::clipboard_image::{read_wayland_png, read_x11_png, x11_has_png, MIME_PNG};
        // 优先 wl-paste：dde-kwin Wayland session 下 GUI 应用复制的内容在 Wayland clipboard
        // 桥接到 Xwayland 单/双向不可靠，wl-paste 直接读 wayland 来源最准。
        // 失败 fallback xclip（X11 应用复制 / 我们自己 wl-copy 失败时的兜底）。
        // treeland 上 X11 应用的复制会桥接进 Wayland 剪贴板；反过来后台的 xclip 因为没有键盘
        // 焦点被 wlroots 拒读（`target ... not available`），只能靠 wl-paste。
        if let Some(types) = wayland_clipboard_types() {
            let has = |t: &str| types.iter().any(|x| x == t);
            // 复制的是文件：交给文件轮询发 FILE_OFFER。deepin 剪贴板守护会给文件复制补一份
            // text/plain（内容是 file:// 路径），不跳过的话 Windows 会先后收到路径文本和文件。
            if has("text/uri-list") {
                return self.not_image(LocalRead::Empty);
            }
            // 明确要文本类型：不指定时 wl-paste 可能挑中 image/png 之类。
            // 纯文本优先于图片（LibreOffice 之类复制文字也会附带位图）
            let plain = WAYLAND_TEXT_TYPES.iter().copied().find(|t| has(t));
            if let Some(text) = plain.and_then(|t| unix_try_read("wl-paste", &["--no-newline", "-t", t])) {
                return self.not_image(LocalRead::Item(ClipboardItem::Text(text)));
            }
            // 截图、浏览器「复制图片」：有 image/png、没有纯文本（浏览器会附带 text/html，不要它）
            if has(MIME_PNG) {
                let seq = self.watch.as_ref().and_then(|w| w.current());
                return self.read_image(seq, read_wayland_png);
            }
            let other = types.iter().map(String::as_str).find(|t| t.starts_with("text/"));
            if let Some(text) = other.and_then(|t| unix_try_read("wl-paste", &["--no-newline", "-t", t])) {
                return self.not_image(LocalRead::Item(ClipboardItem::Text(text)));
            }
        }
        if let Some(text) = unix_try_read("xclip", &["-selection", "clipboard", "-o"]) {
            return self.not_image(LocalRead::Item(ClipboardItem::Text(text)));
        }
        // X11 会话（或 dde-kwin 上 X11 应用复制、没桥接进 Wayland）：没有变化通知，每轮都读
        if x11_has_png() {
            return self.read_image(None, read_x11_png);
        }
        self.not_image(LocalRead::Empty)
    }

    fn read_image(&mut self, seq: Option<u64>, fetch: fn() -> Option<Vec<u8>>) -> LocalRead {
        use crate::clipboard_image::{bytes_hash, ImageItem};
        if seq.is_some() && seq == self.image_seq {
            return LocalRead::Unchanged;
        }
        // 读失败（剪贴板主人刚退出之类）：不记计数，下轮再试
        let Some(raw) = fetch() else {
            return LocalRead::Unchanged;
        };
        self.image_seq = seq;
        let raw_hash = bytes_hash(&raw);
        if self.last_raw == Some(raw_hash) {
            return LocalRead::Unchanged;
        }
        self.last_raw = Some(raw_hash);
        match ImageItem::from_png(raw) {
            Ok((img, _)) => LocalRead::Item(ClipboardItem::Image(img)),
            Err(e) => {
                log::warn!("clipboard image not synced: {e}");
                LocalRead::Empty
            }
        }
    }
}

#[cfg(unix)]
pub fn unix_write_via(cmd: &str, args: &[&str], data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {cmd}: {e}"))?;
    child
        .stdin
        .as_mut()
        .ok_or("no stdin handle")?
        .write_all(data)
        .map_err(|e| format!("write {cmd}: {e}"))?;
    drop(child.stdin.take());
    let _ = child.wait().map_err(|e| format!("wait {cmd}: {e}"))?;
    Ok(())
}

#[cfg(unix)]
pub fn write_local_clipboard(item: &ClipboardItem) -> Result<(), String> {
    match item {
        ClipboardItem::Text(s) => {
            // 同时写 X11 clipboard (xclip) 和 Wayland clipboard (wl-copy)：
            // - dde-kwin 5.15 单向桥接（Wayland → X11）；X 写入 Wayland 看不见
            // - 同时写两边 → X 应用看 X11 clipboard，Wayland 应用看 Wayland clipboard
            // - wl-copy 老版即使 daemon 不持久，KDE klipper 通常会接管 owner 缓存
            let bytes = s.as_bytes();
            let r1 = unix_write_via("xclip", &["-selection", "clipboard", "-i"], bytes);
            let r2 = unix_write_via("wl-copy", &[], bytes);
            // 任一成功即视为成功
            if r1.is_ok() || r2.is_ok() {
                if r1.is_err() {
                    log::debug!("xclip write failed: {:?}", r1);
                }
                if r2.is_err() {
                    log::debug!("wl-copy write failed: {:?}", r2);
                }
                Ok(())
            } else {
                Err(format!("both xclip and wl-copy failed: {:?} / {:?}", r1, r2))
            }
        }
        ClipboardItem::Image(img) => crate::clipboard_image::write_local(img, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_hash_is_unchanged_by_the_image_variant() {
        // 文字 hash 算法没变：升级后两端混跑（一端旧版）时文本防回传照常
        let h = ClipboardItem::Text("abc".into()).hash();
        let mut want = 0xcbf29ce484222325u64;
        for b in [0x01u8, b'a', b'b', b'c'] {
            want ^= b as u64;
            want = want.wrapping_mul(0x100000001b3);
        }
        assert_eq!(h, want);
    }

    #[test]
    fn image_item_uses_pixel_hash_and_png_payload() {
        use crate::clipboard_image::{ImageItem, Rgba};
        let img = Rgba {
            width: 2,
            height: 1,
            pixels: vec![1, 2, 3, 255, 4, 5, 6, 255],
        };
        let item = ImageItem::from_rgba(&img).unwrap();
        let ci = ClipboardItem::Image(item.clone());
        assert_eq!(ci.type_byte(), 0x02);
        assert_eq!(ci.hash(), item.hash);
        assert_eq!(ci.payload(), item.png.as_slice());
        assert!(format!("{ci:?}").contains("2x1"));
    }
}
