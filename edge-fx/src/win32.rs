//! Windows overlay: a click-through, per-pixel-alpha layered window
//! (`UpdateLayeredWindow` with a premultiplied 32-bit DIB).
//!
//! The effect thread is made per-monitor DPI aware so its coordinates are the
//! physical pixels that low-level mouse hooks and `EnumDisplaySettings` report,
//! whatever the awareness of the rest of the process.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromPoint, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, HMENU, DispatchMessageW, GetCursorPos, MsgWaitForMultipleObjectsEx,
    PeekMessageW, PostThreadMessageW, RegisterClassW, SetWindowPos, ShowWindow,
    TranslateMessage, UpdateLayeredWindow, HTTRANSPARENT, HWND_TOPMOST, MSG,
    MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WM_APP, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::render::Frame;
use crate::scene::Place;
use crate::{Backend, Edge, Point, Rect, Waker};

const WM_WAKE: u32 = WM_APP + 0x2e;

pub(crate) struct Win32 {
    hwnd: HWND,
    screen_dc: HDC,
    mem_dc: HDC,
    dib: Option<(HBITMAP, HGDIOBJ, *mut u32, i32, i32)>,
    visible: bool,
    tid: u32,
    last_frame: Instant,
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

impl Win32 {
    pub(crate) fn new() -> Option<Self> {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(None).ok()?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: w!("lan-mouse-edge-fx"),
                ..Default::default()
            };
            // fails harmlessly if a previous instance in this process registered it
            let _ = RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("lan-mouse-edge-fx"),
                w!("lan-mouse-edge-fx"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                HWND::default(),
                HMENU::default(),
                instance,
                None,
            )
            .map_err(|e| log::warn!("edge fx: CreateWindowExW: {e}"))
            .ok()?;
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            Some(Self {
                hwnd,
                screen_dc,
                mem_dc,
                dib: None,
                visible: false,
                tid: GetCurrentThreadId(),
                last_frame: Instant::now(),
            })
        }
    }

    /// 32-bit top-down DIB of at least `w` x `h`; returns the pixels and the stride
    unsafe fn bits(&mut self, w: i32, h: i32) -> Option<(*mut u32, i32)> {
        if let Some((_, _, bits, cw, ch)) = self.dib {
            if cw >= w && ch >= h {
                return Some((bits, cw));
            }
        }
        if let Some((bmp, old, ..)) = self.dib.take() {
            SelectObject(self.mem_dc, old);
            let _ = DeleteObject(bmp);
        }
        // some headroom so a growing effect does not reallocate every frame
        let (cw, ch) = ((w + 64).max(128), (h + 64).max(256));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cw,
                biHeight: -ch,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(self.mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
            .map_err(|e| log::warn!("edge fx: CreateDIBSection: {e}"))
            .ok()?;
        let old = SelectObject(self.mem_dc, bmp);
        let bits = bits as *mut u32;
        self.dib = Some((bmp, old, bits, cw, ch));
        Some((bits, cw))
    }

    fn pump(&mut self) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                if msg.hwnd.0.is_null() && msg.message == WM_WAKE {
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

fn monitor_rect(mon: HMONITOR) -> Option<Rect> {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool().then(|| {
        let r = mi.rcMonitor;
        Rect {
            x: r.left,
            y: r.top,
            w: r.right - r.left,
            h: r.bottom - r.top,
        }
    })
}

fn center(r: Rect) -> POINT {
    POINT {
        x: r.x + r.w / 2,
        y: r.y + r.h / 2,
    }
}

/// DPI scale of the monitor showing `output`; callable from any thread
pub(crate) fn monitor_scale(output: Rect) -> f32 {
    // per-thread DPI awareness decides what GetDpiForMonitor reports (96 when unaware)
    static CACHE: Mutex<Vec<(Rect, f32, Instant)>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap();
    cache.retain(|(_, _, t)| t.elapsed() < Duration::from_secs(5));
    if let Some((_, s, _)) = cache.iter().find(|(r, ..)| *r == output) {
        return *s;
    }
    let s = unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mon = MonitorFromPoint(center(output), MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (96u32, 96u32);
        let s = match GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut x, &mut y) {
            Ok(()) => x as f32 / 96.0,
            Err(_) => 1.0,
        };
        if !prev.0.is_null() {
            SetThreadDpiAwarenessContext(prev);
        }
        s
    };
    cache.push((output, s, Instant::now()));
    s
}

impl Backend for Win32 {
    fn place(&mut self, edge: Edge, output: Rect, point: Point) -> Option<(Place, Point)> {
        Some((
            Place {
                edge,
                output,
                scale: monitor_scale(output).clamp(0.5, 4.0),
            },
            point,
        ))
    }

    fn locate_pointer(&mut self) -> Option<(Rect, Point)> {
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p) }.ok()?;
        let mon = unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) };
        Some((monitor_rect(mon)?, (p.x, p.y)))
    }

    fn primary_output(&mut self) -> Option<Rect> {
        monitor_rect(unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) })
    }

    fn present(&mut self, frame: Option<(&Place, &Frame)>) {
        unsafe {
            let Some((_, f)) = frame.filter(|(_, f)| f.w > 0 && f.h > 0) else {
                if self.visible {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                    self.visible = false;
                }
                return;
            };
            let (w, h) = (f.w as i32, f.h as i32);
            let Some((bits, stride)) = self.bits(w, h) else {
                return;
            };
            for row in 0..f.h {
                let dst = std::slice::from_raw_parts_mut(bits.add(row * stride as usize), f.w);
                dst.copy_from_slice(&f.px[row * f.w..(row + 1) * f.w]);
            }
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let dst = POINT { x: f.x, y: f.y };
            let size = SIZE { cx: w, cy: h };
            let src = POINT::default();
            if let Err(e) = UpdateLayeredWindow(
                self.hwnd,
                self.screen_dc,
                Some(&dst),
                Some(&size),
                self.mem_dc,
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            ) {
                log::debug!("edge fx: UpdateLayeredWindow: {e}");
                return;
            }
            if !self.visible {
                // re-assert topmost: other topmost windows (taskbar) may have gone above us
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                self.visible = true;
            }
        }
    }

    fn wait(&mut self, animating: bool) {
        if animating {
            // pace to the compositor; DwmFlush returns right away if nothing is composed
            let _ = unsafe { DwmFlush() };
            let frame = Duration::from_micros(16_667);
            let el = self.last_frame.elapsed();
            if el < frame / 2 {
                std::thread::sleep(frame - el);
            }
            self.last_frame = Instant::now();
        } else {
            unsafe {
                MsgWaitForMultipleObjectsEx(None, u32::MAX, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            self.last_frame = Instant::now();
        }
        self.pump();
    }

    fn waker(&self) -> Waker {
        let tid = self.tid;
        Box::new(move || unsafe {
            let _ = PostThreadMessageW(tid, WM_WAKE, WPARAM(0), LPARAM(0));
        })
    }
}

impl Drop for Win32 {
    fn drop(&mut self) {
        unsafe {
            if let Some((bmp, old, ..)) = self.dib.take() {
                SelectObject(self.mem_dc, old);
                let _ = DeleteObject(bmp);
            }
            let _ = DeleteDC(self.mem_dc);
        }
    }
}
