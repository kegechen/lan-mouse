//! 位图剪贴板（线上 `0x02` 帧 = PNG 字节）。
//!
//! - **Windows 读**：剪贴板里有文字时优先文字（Word/Excel 复制文字会顺带放一份位图渲染），
//!   没有文字才读图。arboard 先取注册格式 `PNG`（保留透明度），没有再取 `CF_DIBV5`
//!   （系统会从 `CF_DIB`/`CF_BITMAP` 合成），转 RGBA 后编码成 PNG。
//! - **Windows 写**：arboard `set_image` 同时放 `PNG` 和 `CF_DIBV5`，画图/Office/微信都能粘。
//! - **Linux 读**：剪贴板没有纯文本、有 `image/png` 时用 `wl-paste` 读原始 PNG 直接发，
//!   不重新编码；X11 会话退到 `xclip`。
//! - **Linux 写**：wlr data-control 直接提供 `image/png`，没有 data-control 时退到 wl-copy / xclip。
//!
//! 防回传的 hash 按**像素**算而不是按 PNG 字节：deepin 剪贴板守护接管剪贴板后会把 PNG
//! 重新编码（字节变、像素不变），Windows 上 arboard 写入时也会重新编码。

use std::sync::{Arc, Mutex};

/// 单张图片 PNG 的上限（线上帧上限也按它放宽）；4K 截图一般只有几 MB。
pub const MAX_PNG_BYTES: usize = 64 << 20;
/// 解码时允许的最大边长，挡住恶意/损坏 PNG 声明的超大尺寸。
const MAX_SIDE: u32 = 16384;

/// 8 位 RGBA 像素（行优先、自上而下）。
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// 剪贴板里的一张图：线上传的 PNG 字节 + 像素 hash（防回传）。
#[derive(Clone, PartialEq, Eq)]
pub struct ImageItem {
    pub png: Arc<Vec<u8>>,
    pub hash: u64,
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Debug for ImageItem {
    // 别把几 MB 的 PNG 字节打进日志
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Image({}x{}, {} bytes, hash {:x})",
            self.width,
            self.height,
            self.png.len(),
            self.hash
        )
    }
}

impl ImageItem {
    /// 本机读到的像素 → 编码成 PNG 发给对端。
    pub fn from_rgba(img: &Rgba) -> Result<Self, String> {
        let png = encode_png(img)?;
        if png.len() > MAX_PNG_BYTES {
            return Err(format!(
                "{}x{} image is {} MB as PNG, over the {} MB limit",
                img.width,
                img.height,
                png.len() >> 20,
                MAX_PNG_BYTES >> 20
            ));
        }
        Ok(Self {
            png: Arc::new(png),
            hash: pixel_hash(img),
            width: img.width,
            height: img.height,
        })
    }

    /// 现成的 PNG（对端发来的 / Linux 剪贴板里读到的）→ 解码算 hash，顺带交回像素。
    pub fn from_png(png: Vec<u8>) -> Result<(Self, Rgba), String> {
        if png.len() > MAX_PNG_BYTES {
            return Err(format!(
                "PNG is {} MB, over the {} MB limit",
                png.len() >> 20,
                MAX_PNG_BYTES >> 20
            ));
        }
        let img = decode_png(&png)?;
        let item = Self {
            png: Arc::new(png),
            hash: pixel_hash(&img),
            width: img.width,
            height: img.height,
        };
        Ok((item, img))
    }
}

pub fn decode_png(png: &[u8]) -> Result<Rgba, String> {
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    reader.limits(limits);
    let img = reader.decode().map_err(|e| format!("decode png: {e}"))?;
    let (width, height) = (img.width(), img.height());
    Ok(Rgba {
        width,
        height,
        pixels: img.into_rgba8().into_raw(),
    })
}

/// 编码成 PNG。全不透明的图按 RGB 存（截图基本都是，省 1/4 数据）；
/// 压缩用 Fast：截图这类大块平色的图压缩率差不多，速度快得多。
pub fn encode_png(img: &Rgba) -> Result<Vec<u8>, String> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{ExtendedColorType, ImageEncoder};
    let expect = img.width as usize * img.height as usize * 4;
    if img.width == 0 || img.height == 0 || img.pixels.len() != expect {
        return Err(format!(
            "bad image buffer: {}x{} with {} bytes",
            img.width,
            img.height,
            img.pixels.len()
        ));
    }
    let mut out = Vec::new();
    let enc = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive);
    let r = if img.pixels.chunks_exact(4).all(|p| p[3] == 255) {
        let rgb: Vec<u8> = img
            .pixels
            .chunks_exact(4)
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect();
        enc.write_image(&rgb, img.width, img.height, ExtendedColorType::Rgb8)
    } else {
        enc.write_image(&img.pixels, img.width, img.height, ExtendedColorType::Rgba8)
    };
    r.map_err(|e| format!("encode png: {e}"))?;
    Ok(out)
}

/// alpha 全为 0 的位图当作不透明：有些程序放的 32 位 DIB 根本不填 alpha 字节，
/// 原样转过去对端会粘出一张全透明的图。
pub fn fix_alpha(img: &mut Rgba) {
    if img.pixels.chunks_exact(4).all(|p| p[3] == 0) {
        for p in img.pixels.chunks_exact_mut(4) {
            p[3] = 255;
        }
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 像素 hash（防回传用）。全透明像素的颜色没有意义（Qt 按预乘 alpha 存，读回来就是 0），
/// 一律按 0 算，免得来回转一趟 hash 对不上。
pub fn pixel_hash(img: &Rgba) -> u64 {
    let mut h = FNV_OFFSET ^ 0x02;
    for v in [img.width, img.height] {
        h = (h ^ v as u64).wrapping_mul(FNV_PRIME);
    }
    for p in img.pixels.chunks_exact(4) {
        let v = if p[3] == 0 {
            0
        } else {
            u32::from_le_bytes([p[0], p[1], p[2], p[3]])
        };
        h = (h ^ v as u64).wrapping_mul(FNV_PRIME);
    }
    h
}

/// 原始字节 hash：Linux 轮询读到的 PNG 跟上次一字不差就不用再解码。
pub fn bytes_hash(b: &[u8]) -> u64 {
    let mut h = FNV_OFFSET ^ b.len() as u64;
    let mut chunks = b.chunks_exact(8);
    for c in &mut chunks {
        let v = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        h = (h ^ v).wrapping_mul(FNV_PRIME);
    }
    for &x in chunks.remainder() {
        h = (h ^ x as u64).wrapping_mul(FNV_PRIME);
    }
    h
}

/// 收到对端的 PNG：解码一次，先记下像素 hash（本机轮询读回来时据此认出是对端发的，
/// 不再发回去），再写本机剪贴板。返回图片尺寸供日志用。
pub fn apply_incoming(
    png: Vec<u8>,
    last_hash: &Mutex<Option<u64>>,
) -> Result<(u32, u32), String> {
    let (item, img) = ImageItem::from_png(png)?;
    *last_hash.lock().unwrap() = Some(item.hash);
    write_local(&item, Some(img))?;
    Ok((item.width, item.height))
}

// ===========================================================================
// 平台层
// ===========================================================================

#[cfg(windows)]
pub enum Probe {
    Image(ImageItem),
    NotImage,
    /// 剪贴板正被别的程序占着，下轮再试
    Busy,
}

/// 剪贴板里有没有位图（不打开剪贴板）。复制的是文件（`CF_HDROP`）时不算：交给文件轮询。
#[cfg(windows)]
pub fn has_image_format() -> bool {
    use windows::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
    use windows::Win32::System::Ole::{CF_BITMAP, CF_DIB, CF_DIBV5, CF_HDROP};
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() {
            return false;
        }
        let png = RegisterClipboardFormatW(windows::core::w!("PNG"));
        [CF_DIB.0 as u32, CF_DIBV5.0 as u32, CF_BITMAP.0 as u32, png]
            .into_iter()
            .any(|f| f != 0 && IsClipboardFormatAvailable(f).is_ok())
    }
}

#[cfg(windows)]
pub fn read_image() -> Probe {
    let mut clip = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(_) => return Probe::Busy,
    };
    match clip.get_image() {
        Ok(data) => {
            let mut img = Rgba {
                width: data.width as u32,
                height: data.height as u32,
                pixels: data.bytes.into_owned(),
            };
            fix_alpha(&mut img);
            match ImageItem::from_rgba(&img) {
                Ok(item) => Probe::Image(item),
                Err(e) => {
                    log::warn!("clipboard image not synced: {e}");
                    Probe::NotImage
                }
            }
        }
        Err(arboard::Error::ClipboardOccupied) => Probe::Busy,
        Err(e) => {
            log::debug!("clipboard image unreadable: {e}");
            Probe::NotImage
        }
    }
}

/// 写本机剪贴板。`decoded` 是调用方已经解出来的像素（没有就现解）。
#[cfg(windows)]
pub fn write_local(item: &ImageItem, decoded: Option<Rgba>) -> Result<(), String> {
    let img = match decoded {
        Some(img) => img,
        None => decode_png(&item.png)?,
    };
    let mut clip = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    clip.set_image(arboard::ImageData {
        width: img.width as usize,
        height: img.height as usize,
        bytes: img.pixels.into(),
    })
    .map_err(|e| e.to_string())
}

#[cfg(unix)]
pub const MIME_PNG: &str = "image/png";

#[cfg(unix)]
fn read_bytes(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// Wayland 剪贴板里的 PNG 原始字节。
#[cfg(unix)]
pub fn read_wayland_png() -> Option<Vec<u8>> {
    read_bytes("wl-paste", &["-t", MIME_PNG])
}

/// X11 CLIPBOARD 是否提供 `image/png`。
#[cfg(unix)]
pub fn x11_has_png() -> bool {
    read_bytes("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .map(|t| String::from_utf8_lossy(&t).lines().any(|l| l.trim() == MIME_PNG))
        .unwrap_or(false)
}

#[cfg(unix)]
pub fn read_x11_png() -> Option<Vec<u8>> {
    read_bytes("xclip", &["-selection", "clipboard", "-t", MIME_PNG, "-o"])
}

/// deepin 25 (treeland) 的 `dde-clipboard-daemon` 会立刻读走并接管没有此标记的剪贴板；
/// 但它向 XWayland 的 `O_NONBLOCK` 管道回写时会在 64 KiB 处截断，导致 XWayland 应用（如微信
/// `QT_QPA_PLATFORM=xcb`）粘贴 >64 KiB 截图时 `libpng error: Read Error`。
/// clipsync 常驻且由 `wl-selection` 线程持续应答，带上此标记让守护进程不抢所有权；
/// `dde-clipboard` 剪贴板历史界面不看此标记，仍能正常显示截图。
#[cfg(unix)]
const MIME_DEEPIN_SAVED: &str = "application/x.deepin-clipboard-daemon.saved-for-wayland";

/// 写本机剪贴板：PNG 原样交出去，Linux 这边不需要像素。
#[cfg(unix)]
pub fn write_local(item: &ImageItem, _decoded: Option<Rgba>) -> Result<(), String> {
    match crate::file::wl_selection::set_selection(vec![
        (MIME_PNG.to_string(), Arc::clone(&item.png)),
        (MIME_DEEPIN_SAVED.to_string(), Arc::new(Vec::new())),
    ]) {
        Ok(()) => Ok(()),
        Err(e) => {
            log::debug!("data-control image selection failed ({e}); falling back to wl-copy/xclip");
            let png = item.png.as_slice();
            let r1 = crate::clipboard_text::unix_write_via("wl-copy", &["-t", MIME_PNG], png);
            let r2 = crate::clipboard_text::unix_write_via(
                "xclip",
                &["-selection", "clipboard", "-t", MIME_PNG, "-i"],
                png,
            );
            if r1.is_ok() || r2.is_ok() {
                Ok(())
            } else {
                Err(format!("data-control: {e}; wl-copy: {r1:?}; xclip: {r2:?}"))
            }
        }
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(w: u32, h: u32, alpha: impl Fn(u32, u32) -> u8) -> Rgba {
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                pixels.extend_from_slice(&[(x * 7) as u8, (y * 13) as u8, (x ^ y) as u8, alpha(x, y)]);
            }
        }
        Rgba {
            width: w,
            height: h,
            pixels,
        }
    }

    #[test]
    fn opaque_roundtrip_keeps_pixels_and_hash() {
        let img = sample(64, 40, |_, _| 255);
        let item = ImageItem::from_rgba(&img).unwrap();
        let (back, decoded) = ImageItem::from_png(item.png.to_vec()).unwrap();
        assert_eq!((back.width, back.height), (64, 40));
        assert_eq!(decoded.pixels, img.pixels);
        assert_eq!(back.hash, item.hash);
    }

    #[test]
    fn opaque_image_is_stored_as_rgb() {
        let img = sample(32, 32, |_, _| 255);
        let png = encode_png(&img).unwrap();
        // IHDR 的 color type 在第 25 字节：2 = RGB，6 = RGBA
        assert_eq!(png[25], 2);
        let translucent = sample(32, 32, |x, _| if x < 4 { 128 } else { 255 });
        assert_eq!(encode_png(&translucent).unwrap()[25], 6);
    }

    #[test]
    fn translucent_roundtrip_keeps_alpha() {
        let img = sample(20, 20, |x, y| ((x + y) * 6) as u8);
        let item = ImageItem::from_rgba(&img).unwrap();
        let (back, decoded) = ImageItem::from_png(item.png.to_vec()).unwrap();
        assert_eq!(decoded.pixels, img.pixels);
        assert_eq!(back.hash, item.hash);
    }

    #[test]
    fn hash_ignores_color_of_fully_transparent_pixels() {
        let a = sample(8, 8, |x, _| if x == 0 { 0 } else { 255 });
        let mut b = Rgba {
            width: 8,
            height: 8,
            pixels: a.pixels.clone(),
        };
        for p in b.pixels.chunks_exact_mut(4).filter(|p| p[3] == 0) {
            p[0] = 0;
            p[1] = 0;
            p[2] = 0;
        }
        assert_ne!(a.pixels, b.pixels);
        assert_eq!(pixel_hash(&a), pixel_hash(&b));
    }

    #[test]
    fn hash_depends_on_pixels_and_shape() {
        let a = sample(8, 8, |_, _| 255);
        let mut b = Rgba {
            width: 8,
            height: 8,
            pixels: a.pixels.clone(),
        };
        b.pixels[5] ^= 1;
        assert_ne!(pixel_hash(&a), pixel_hash(&b));
        let c = Rgba {
            width: 4,
            height: 16,
            pixels: a.pixels.clone(),
        };
        assert_ne!(pixel_hash(&a), pixel_hash(&c));
    }

    #[test]
    fn all_zero_alpha_becomes_opaque() {
        let mut img = sample(4, 4, |_, _| 0);
        fix_alpha(&mut img);
        assert!(img.pixels.chunks_exact(4).all(|p| p[3] == 255));
        let mut partly = sample(4, 4, |x, _| if x == 0 { 0 } else { 200 });
        fix_alpha(&mut partly);
        assert_eq!(partly.pixels[3], 0);
        assert_eq!(partly.pixels[7], 200);
    }

    #[test]
    fn garbage_and_oversized_inputs_are_rejected() {
        assert!(ImageItem::from_png(b"not a png".to_vec()).is_err());
        assert!(ImageItem::from_png(vec![0u8; MAX_PNG_BYTES + 1]).is_err());
        let bad = Rgba {
            width: 3,
            height: 3,
            pixels: vec![0; 5],
        };
        assert!(encode_png(&bad).is_err());
    }

    #[test]
    fn bytes_hash_sees_every_byte() {
        let a: Vec<u8> = (0..1001u32).map(|i| i as u8).collect();
        let mut b = a.clone();
        b[1000] ^= 1;
        assert_ne!(bytes_hash(&a), bytes_hash(&b));
        assert_eq!(bytes_hash(&a), bytes_hash(&a.clone()));
        assert_ne!(bytes_hash(&a[..8]), bytes_hash(&a[..9]));
    }
}
