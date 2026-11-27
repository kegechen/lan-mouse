use async_trait::async_trait;
use core::task::{Context, Poll};
use futures::Stream;
use once_cell::unsync::Lazy;

use std::collections::HashSet;
use std::ptr::{addr_of, addr_of_mut};

use futures::executor::block_on;
use std::default::Default;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex};
use std::task::ready;
use std::{pin::Pin, thread};
use tokio::sync::mpsc::{channel, Receiver, Sender};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{FALSE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplaySettingsW, DEVMODEW, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, ENUM_CURRENT_SETTINGS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    VIRTUAL_KEY, VK_CAPITAL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL,
    VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DispatchMessageW, GetCursorPos, GetMessageW, KillTimer,
    PostThreadMessageW, RegisterClassW, SetCursorPos, SetTimer, SetWindowsHookExW, ShowCursor,
    TranslateMessage, EDD_GET_DEVICE_INTERFACE_NAME, HHOOK, HMENU, HOOKPROC, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_STYLE,
    WM_DISPLAYCHANGE, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_USER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
    WNDPROC,
};

use input_event::{
    scancode::{self, Linux},
    Event, KeyboardEvent, PointerEvent, BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT,
};

use super::{Capture, CaptureError, CaptureEvent, Position};

enum Request {
    Create(Position),
    Destroy(Position),
}

pub struct WindowsInputCapture {
    event_rx: Receiver<(Position, CaptureEvent)>,
    msg_thread: Option<std::thread::JoinHandle<()>>,
    /// 下一次 release 是对端从它那侧边缘交回控制权（hint_release_to_edge 置位）
    release_to_edge: bool,
}

enum EventType {
    Request = 0,
    Release = 1,
    Exit = 2,
}

unsafe fn signal_message_thread(event_type: EventType) {
    post_message_thread(event_type, 0);
}

unsafe fn post_message_thread(event_type: EventType, lparam: isize) {
    if let Some(event_tid) = get_event_tid() {
        PostThreadMessageW(event_tid, WM_USER, WPARAM(event_type as usize), LPARAM(lparam)).unwrap();
    } else {
        panic!();
    }
}

#[async_trait]
impl Capture for WindowsInputCapture {
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        unsafe {
            {
                let mut requests = REQUEST_BUFFER.lock().unwrap();
                requests.push(Request::Create(pos));
            }
            signal_message_thread(EventType::Request);
        }
        Ok(())
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        unsafe {
            {
                let mut requests = REQUEST_BUFFER.lock().unwrap();
                requests.push(Request::Destroy(pos));
            }
            signal_message_thread(EventType::Request);
        }
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        // lParam=1：释放后把光标放回当初越界的那条边（见消息循环 Release 分支）
        let to_edge = std::mem::take(&mut self.release_to_edge);
        unsafe { post_message_thread(EventType::Release, to_edge as isize) };
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }

    fn hint_release_to_edge(&mut self) {
        self.release_to_edge = true;
    }
}

static mut REQUEST_BUFFER: Mutex<Vec<Request>> = Mutex::new(Vec::new());
static mut ACTIVE_CLIENT: Option<Position> = None;
static mut CLIENTS: Lazy<HashSet<Position>> = Lazy::new(HashSet::new);
static mut EVENT_TX: Option<Sender<(Position, CaptureEvent)>> = None;
static mut EVENT_THREAD_ID: AtomicU32 = AtomicU32::new(0);
unsafe fn set_event_tid(tid: u32) {
    EVENT_THREAD_ID.store(tid, Ordering::SeqCst);
}
unsafe fn get_event_tid() -> Option<u32> {
    match EVENT_THREAD_ID.load(Ordering::SeqCst) {
        0 => None,
        id => Some(id),
    }
}

static mut ENTRY_POINT: (i32, i32) = (0, 0);
// 系统光标每帧 motion 后会被 SetCursorPos 推回这个锚点（激活时 = 入口屏幕中心），
// 所以 to_mouse_event 看到的 pt - MOTION_ANCHOR 就是本帧 raw delta，不会因为
// Windows 把系统光标 clamp 在屏幕边界而卡住 — 这正是入口贴近主屏边缘时
// "远端某方向无法移动 / 自动反向跳" 的根因。
static mut MOTION_ANCHOR: (i32, i32) = (0, 0);
// 自注入 SetCursorPos 触发的 mouse hook fire 计数：mouse_proc 看到 >0 就 decrement 并 swallow,
// 不让 reset 自身的 hook fire 被当成用户输入而产生反向 motion。
static INJECTED_MOTION: AtomicU32 = AtomicU32::new(0);

unsafe fn warp_cursor_to(point: (i32, i32)) {
    INJECTED_MOTION.fetch_add(1, Ordering::SeqCst);
    let _ = SetCursorPos(point.0, point.1);
}

/// 对端交回控制权后光标的落点：当初越界的入口点，再沿越界方向往屏内缩几个像素。
/// 缩进必须大于 at_barrier 的 BARRIER_TOL（2px），否则 dwell 兜底会把落点当成"贴边"，
/// 手一抖就又开始越界倒计时。
fn edge_return_point(entry: (i32, i32), pos: Position, displays: &[RECT]) -> (i32, i32) {
    const RETURN_INSET: i32 = 8;
    let (x, y) = entry;
    let inside = match pos {
        Position::Left => (x + RETURN_INSET, y),
        Position::Right => (x - RETURN_INSET, y),
        Position::Top => (x, y + RETURN_INSET),
        Position::Bottom => (x, y - RETURN_INSET),
    };
    if in_display_region(inside, displays) {
        inside
    } else {
        entry
    }
}

unsafe fn anchor_for_entry(entry: (i32, i32), displays: &[RECT]) -> (i32, i32) {
    if let Some(d) = displays.iter().find(|d| is_within_dp_region(entry, d)) {
        ((d.left + d.right) / 2, (d.top + d.bottom) / 2)
    } else {
        entry
    }
}

// === lan-mouse dwell-time patch (sticky corners) ===
// 鼠标必须在屏幕边界停留 N 毫秒才会越界，避免误触。
// 通过环境变量 LAN_MOUSE_DWELL_MS 配置（默认 0 = 关闭，恢复原行为）。
// 实现机制：第一次撞边界时设置 PENDING_BARRIER + Win32 SetTimer，鼠标
// 离开边界时取消 timer；timer fire 时（即使鼠标静止）window_proc 用
// GetCursorPos 复查光标仍贴边即激活。
const DWELL_TIMER_ID: usize = 0xD05E;
// 三元组：(barrier 方向, 入口点 clamp 到 display 内, dwell 起始时间)
// 起始时间用于 mouse-motion 路径激活（绕开 WM_TIMER 在 message queue 里被
// mouse 输入消息饿死的问题）。
static mut PENDING_BARRIER: Option<(Position, (i32, i32), std::time::Instant)> = None;
static mut MSG_HWND: HWND = HWND(std::ptr::null_mut());
// 最近一次从远端释放回本机的 (方向, 时刻)；release-cooldown 用它判断是否在冷却期。
// 与 ACTIVE_CLIENT 等一样只在 message_thread（LL hook 安装线程）访问，无需额外同步。
static mut LAST_RELEASE: Option<(Position, std::time::Instant)> = None;

fn dwell_ms() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CACHED: AtomicU64 = AtomicU64::new(u64::MAX);
    let v = CACHED.load(Ordering::Relaxed);
    if v != u64::MAX {
        return v;
    }
    let parsed = std::env::var("LAN_MOUSE_DWELL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    CACHED.store(parsed, Ordering::Relaxed);
    parsed
}

// === lan-mouse crossing-margin patch (借鉴 mykvm CROSSING_MARGIN) ===
// 进入远端前要求光标越过【源屏边缘】>= N px（"穿越确认余量"），过滤"贴边/手抖
// 擦边 1px 即误触发"。通过 LAN_MOUSE_ENTER_MARGIN 配置（默认 0 = 关闭）。
// 只作用于 entered_barrier 立即穿越路径；dwell 的 at_barrier 兜底不受影响。
// 注：一次真实越界 overshoot 恒 >= 1，所以 margin=0 时判定 >=0 永真 = 行为与今天一致。
fn enter_margin() -> i32 {
    use std::sync::atomic::{AtomicI32, Ordering};
    static CACHED: AtomicI32 = AtomicI32::new(i32::MIN);
    let v = CACHED.load(Ordering::Relaxed);
    if v != i32::MIN {
        return v;
    }
    let parsed = std::env::var("LAN_MOUSE_ENTER_MARGIN")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0)
        .max(0);
    CACHED.store(parsed, Ordering::Relaxed);
    parsed
}

// === lan-mouse release-cooldown patch (借鉴 mykvm hysteresis) ===
// 从远端切回本机后，N ms 内不再自动激活"刚释放的那一侧"，防止释放瞬间贴边
// 立刻又被吸回去来回横跳。通过 LAN_MOUSE_REARM_MS 配置（默认 0 = 关闭，永不阻塞）。
// 注：因 MOTION_ANCHOR 每帧把光标 warp 回入口屏中心，释放后光标通常落在屏幕中央，
// 该冷却在当前 Windows 实现里很少触发，属防御性补强（如 ping 超时/远端发起的释放）。
fn rearm_ms() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CACHED: AtomicU64 = AtomicU64::new(u64::MAX);
    let v = CACHED.load(Ordering::Relaxed);
    if v != u64::MAX {
        return v;
    }
    let parsed = std::env::var("LAN_MOUSE_REARM_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    CACHED.store(parsed, Ordering::Relaxed);
    parsed
}

/// 多屏时整个虚拟桌面算【一个整体】：只有桌面外轮廓（最左/最右/最上/最下）才是
/// barrier，屏幕之间的接缝不是。
///
/// 判据：从 `display` 在 `pos` 方向的边缘再往外探 1px，若探测点落在另一块屏幕里，
/// 说明这条边是内部接缝 → 不是 barrier。
///
/// 逐点探测而非取全局 min/max，是为了正确处理错位/不等高的扩展屏：例如左屏顶边
/// 高于右屏顶边时，左屏顶边上方确实没有屏幕，它就该算外轮廓的一部分。
fn is_outer_edge(
    display: &RECT,
    point: (i32, i32),
    pos: Position,
    displays: &[RECT],
) -> bool {
    let (x, y) = point;
    let probe = match pos {
        Position::Left => (display.left - 1, y),
        Position::Right => (display.right, y),
        Position::Top => (x, display.top - 1),
        Position::Bottom => (x, display.bottom),
    };
    !in_display_region(probe, displays)
}

/// returns the barrier (outer desktop edge) the point is touching, or None if interior.
/// 只算边的中段触发区（两端各让出半个动画长度，见 [`in_trigger_span`]）。
fn at_barrier(point: (i32, i32), displays: &[RECT]) -> Option<Position> {
    touching_barrier(point, displays, |d| edge_fx::trigger_margin(fx_rect(d)))
}

/// [`at_barrier`]，触发区两端的让边由 `margin(display)` 给出（测试里用固定值）
fn touching_barrier(
    point: (i32, i32),
    displays: &[RECT],
    margin: impl Fn(&RECT) -> i32,
) -> Option<Position> {
    let display = displays.iter().find(|&d| is_within_dp_region(point, d))?;
    let (x, y) = point;
    // 边缘容差：距离边界 <= BARRIER_TOL 像素都视为"贴边"。
    // 原来 1px 太紧 —— dwell 期间 Windows 鼠标抖动 + 用户手抖只要偏离 1px，
    // check_client_activation 的 still_at 判定就 false → cancel_pending 把倒计时
    // 清零，结果"靠边总不容易触发倒计时"。TOL=2 给 3px 死区，匹配 1-2 像素体感。
    const BARRIER_TOL: i32 = 2;
    [
        Position::Left,
        Position::Right,
        Position::Top,
        Position::Bottom,
    ]
    .into_iter()
    .find(|&pos| {
        let touching = match pos {
            Position::Left => x - display.left <= BARRIER_TOL,
            Position::Right => (display.right - 1) - x <= BARRIER_TOL,
            Position::Top => y - display.top <= BARRIER_TOL,
            Position::Bottom => (display.bottom - 1) - y <= BARRIER_TOL,
        };
        // 贴边还不够 —— 必须是虚拟桌面的外轮廓，接缝不算；也不能太靠近这条边的两端
        touching
            && is_outer_edge(display, point, pos, displays)
            && in_trigger_span(point, display, pos, margin(display))
    })
}

// === 跨屏液体动画（edge-fx）===
// 光标靠近可越界的边：边缘鼓起液面迎接它；贴边 dwell 期间光标化成液滴被吸进边缘；
// 越界后液体沿边摊开淡出；对端交回控制权时液滴从边缘冒出、跟着光标断开。
// 渲染在 edge-fx 自己的线程里，这里只投递事件。

// 隐藏 Windows 系统光标 — 配对 ShowCursor 才能恢复（计数器）
static mut CURSOR_HIDDEN: bool = false;

unsafe fn hide_cursor() {
    if !CURSOR_HIDDEN {
        let _ = ShowCursor(false);
        CURSOR_HIDDEN = true;
    }
}

unsafe fn restore_cursor() {
    if CURSOR_HIDDEN {
        let _ = ShowCursor(true);
        CURSOR_HIDDEN = false;
    }
}

fn fx_edge(pos: Position) -> edge_fx::Edge {
    match pos {
        Position::Left => edge_fx::Edge::Left,
        Position::Right => edge_fx::Edge::Right,
        Position::Top => edge_fx::Edge::Top,
        Position::Bottom => edge_fx::Edge::Bottom,
    }
}

fn fx_rect(d: &RECT) -> edge_fx::Rect {
    edge_fx::Rect {
        x: d.left,
        y: d.top,
        w: d.right - d.left,
        h: d.bottom - d.top,
    }
}

fn display_of(point: (i32, i32), displays: &[RECT]) -> Option<RECT> {
    displays.iter().find(|d| is_within_dp_region(point, d)).copied()
}

/// 投递一个"发生在 `pos` 这条边、光标在 `point`"的动画事件
fn fx_post_at(
    make: fn(edge_fx::Edge, edge_fx::Rect, (i32, i32)) -> edge_fx::Event,
    pos: Position,
    point: (i32, i32),
    displays: &[RECT],
) {
    if let Some(d) = display_of(point, displays) {
        edge_fx::post(make(fx_edge(pos), fx_rect(&d), point));
    }
}

fn fx_dwell_start(edge: edge_fx::Edge, output: edge_fx::Rect, point: (i32, i32)) -> edge_fx::Event {
    edge_fx::Event::DwellStart { edge, output, point }
}

fn fx_crossed(edge: edge_fx::Edge, output: edge_fx::Rect, point: (i32, i32)) -> edge_fx::Event {
    edge_fx::Event::Crossed { edge, output, point }
}

fn fx_emerge(edge: edge_fx::Edge, output: edge_fx::Rect, point: (i32, i32)) -> edge_fx::Event {
    edge_fx::Event::Emerge {
        edge,
        at: Some((output, point)),
    }
}

/// 触发区：一条边的两端各让出 `margin`（半个动画长度），只有中段能越界，
/// 动画就不会被屏幕角裁掉。屏幕太短时至少留中间一半。
fn in_trigger_span(point: (i32, i32), display: &RECT, pos: Position, margin: i32) -> bool {
    let (lo, hi, v) = match pos {
        Position::Left | Position::Right => (display.top, display.bottom, point.1),
        Position::Top | Position::Bottom => (display.left, display.right, point.0),
    };
    let m = margin.clamp(0, (hi - lo) / 4);
    v >= lo + m && v < hi - m
}

/// `point` 所在屏幕上，`pos` 这条边的触发区是否包含它
fn trigger_ok(point: (i32, i32), pos: Position, displays: &[RECT]) -> bool {
    display_of(point, displays).is_some_and(|d| {
        in_trigger_span(point, &d, pos, edge_fx::trigger_margin(fx_rect(&d)))
    })
}

/// 光标正在靠近的、有 client 的外轮廓边（液面"吸引"动画用），距离在 attract 范围内
unsafe fn near_client_edge(point: (i32, i32), displays: &[RECT]) -> Option<(Position, RECT)> {
    let d = display_of(point, displays)?;
    let reach = edge_fx::attract_distance(fx_rect(&d));
    let margin = edge_fx::trigger_margin(fx_rect(&d));
    let (x, y) = point;
    (*addr_of!(CLIENTS))
        .iter()
        .filter_map(|&pos| {
            let dist = match pos {
                Position::Left => x - d.left,
                Position::Right => d.right - 1 - x,
                Position::Top => y - d.top,
                Position::Bottom => d.bottom - 1 - y,
            };
            (dist < reach
                && in_trigger_span(point, &d, pos, margin)
                && is_outer_edge(&d, point, pos, displays))
            .then_some((dist, pos))
        })
        .min_by_key(|(dist, _)| *dist)
        .map(|(_, pos)| (pos, d))
}

fn debug_motion() -> bool {
    use std::sync::atomic::{AtomicI8, Ordering};
    static CACHED: AtomicI8 = AtomicI8::new(-1);
    let v = CACHED.load(Ordering::Relaxed);
    if v != -1 {
        return v == 1;
    }
    let parsed = std::env::var("LAN_MOUSE_DEBUG_MOTION")
        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    CACHED.store(if parsed { 1 } else { 0 }, Ordering::Relaxed);
    parsed
}

unsafe fn cancel_pending() {
    if PENDING_BARRIER.take().is_some() {
        let _ = KillTimer(MSG_HWND, DWELL_TIMER_ID);
        edge_fx::post(edge_fx::Event::DwellCancel);
        restore_cursor(); // 取消 dwell 时恢复光标（用户拉回鼠标）
    }
}

/// called from window_proc when WM_TIMER fires; cursor may be anywhere (incl. static)
unsafe fn try_activate_pending() {
    let Some((pos, entry, _)) = PENDING_BARRIER.take() else { return };
    let mut cursor = POINT { x: 0, y: 0 };
    let ok = GetCursorPos(&mut cursor).is_ok()
        && at_barrier((cursor.x, cursor.y), get_display_regions()) == Some(pos)
        && CLIENTS.contains(&pos)
        && ACTIVE_CLIENT.is_none();
    if !ok {
        log::debug!("dwell timer fired but cursor no longer at {pos:?} (or client gone / already active)");
        edge_fx::post(edge_fx::Event::DwellCancel);
        return;
    }
    ACTIVE_CLIENT.replace(pos);
    ENTRY_POINT = entry;
    MOTION_ANCHOR = anchor_for_entry(entry, get_display_regions());
    fx_post_at(fx_crossed, pos, (cursor.x, cursor.y), get_display_regions());
    log::info!(
        "BEGIN (dwell timer): pos={pos:?} entry=({},{}) anchor=({},{})",
        entry.0, entry.1, MOTION_ANCHOR.0, MOTION_ANCHOR.1
    );
    send_blocking(CaptureEvent::Begin);
    warp_cursor_to(MOTION_ANCHOR);
}

fn to_mouse_event(wparam: WPARAM, lparam: LPARAM) -> Option<PointerEvent> {
    let mouse_low_level: MSLLHOOKSTRUCT = unsafe { *(lparam.0 as *const MSLLHOOKSTRUCT) };
    match wparam {
        WPARAM(p) if p == WM_LBUTTONDOWN as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_LEFT,
            state: 1,
        }),
        WPARAM(p) if p == WM_MBUTTONDOWN as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_MIDDLE,
            state: 1,
        }),
        WPARAM(p) if p == WM_RBUTTONDOWN as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_RIGHT,
            state: 1,
        }),
        WPARAM(p) if p == WM_LBUTTONUP as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_LEFT,
            state: 0,
        }),
        WPARAM(p) if p == WM_MBUTTONUP as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_MIDDLE,
            state: 0,
        }),
        WPARAM(p) if p == WM_RBUTTONUP as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_RIGHT,
            state: 0,
        }),
        WPARAM(p) if p == WM_MOUSEMOVE as usize => unsafe {
            let (x, y) = (mouse_low_level.pt.x, mouse_low_level.pt.y);
            // dx/dy 是"本帧 raw delta"：MOTION_ANCHOR 由 mouse_proc 末尾每帧 SetCursorPos
            // 强行维护，所以 pt - MOTION_ANCHOR 就是本帧用户实际移动量，不受系统光标
            // 屏幕边界 clamp 影响。
            let (ex, ey) = MOTION_ANCHOR;
            let (dx, dy) = (x - ex, y - ey);

            // LAN_MOUSE_DEBUG_MOTION=1 时每个 motion 一行 debug，用于排查"远端瞬移 / 卡死"。
            if debug_motion() {
                let mut sys = POINT { x: 0, y: 0 };
                let _ = GetCursorPos(&mut sys);
                log::debug!(
                    "motion pt=({x},{y}) anchor=({ex},{ey}) delta=({dx},{dy}) sys_cursor=({},{})",
                    sys.x,
                    sys.y
                );
            }

            let (dx, dy) = (dx as f64, dy as f64);
            Some(PointerEvent::Motion { time: 0, dx, dy })
        },
        WPARAM(p) if p == WM_MOUSEWHEEL as usize => Some(PointerEvent::AxisDiscrete120 {
            axis: 0,
            value: -(mouse_low_level.mouseData as i32 >> 16),
        }),
        // 水平滚轮（倾斜轮 / 触控板横滑）：axis 1，保持 Upstream #283 的符号方向
        WPARAM(p) if p == WM_MOUSEHWHEEL as usize => Some(PointerEvent::AxisDiscrete120 {
            axis: 1,
            value: mouse_low_level.mouseData as i32 >> 16,
        }),
        WPARAM(p) if p == WM_XBUTTONDOWN as usize || p == WM_XBUTTONUP as usize => {
            let hb = mouse_low_level.mouseData >> 16;
            let button = match hb {
                1 => BTN_BACK,
                2 => BTN_FORWARD,
                _ => {
                    log::warn!("unknown mouse button");
                    return None;
                }
            };
            Some(PointerEvent::Button {
                time: 0,
                button,
                state: if p == WM_XBUTTONDOWN as usize { 1 } else { 0 },
            })
        }
        w => {
            log::warn!("unknown mouse event: {w:?}");
            None
        }
    }
}

/// VK 兜底：某些键盘驱动 / Win Mobile Hotspot / 远程会话场景下 KBDLLHOOKSTRUCT.scanCode
/// 给的是 0（实测 RightAlt 在 Kylin uinput 链路里 raw scanCode=0），scancode 翻译失败
/// release_bind 永远不命中。modifier 键的 vkCode 是稳定的，按 VK 直接映射 Linux scancode。
fn vk_to_linux(vk: u16) -> Option<Linux> {
    let v = VIRTUAL_KEY(vk);
    Some(if v == VK_LMENU { Linux::KeyLeftAlt }
    else if v == VK_RMENU { Linux::KeyRightalt }
    else if v == VK_LCONTROL { Linux::KeyLeftCtrl }
    else if v == VK_RCONTROL { Linux::KeyRightCtrl }
    else if v == VK_LSHIFT { Linux::KeyLeftShift }
    else if v == VK_RSHIFT { Linux::KeyRightShift }
    else if v == VK_LWIN { Linux::KeyLeftMeta }
    else if v == VK_RWIN { Linux::KeyRightmeta }
    else if v == VK_CAPITAL { Linux::KeyCapsLock }
    else if v == VK_ESCAPE { Linux::KeyEsc }
    else { return None })
}

unsafe fn to_key_event(wparam: WPARAM, lparam: LPARAM) -> Option<KeyboardEvent> {
    let kybrdllhookstruct: KBDLLHOOKSTRUCT = *(lparam.0 as *const KBDLLHOOKSTRUCT);
    // 先定 state；SYSKEYUP 原来误写成 state:1（Alt 键属 SYSKEY 路径，导致放手算成按下）
    let state: u8 = if wparam.0 == WM_KEYDOWN as usize || wparam.0 == WM_SYSKEYDOWN as usize {
        1
    } else if wparam.0 == WM_KEYUP as usize || wparam.0 == WM_SYSKEYUP as usize {
        0
    } else {
        return None;
    };

    let mut scan_code = kybrdllhookstruct.scanCode;
    log::trace!("scan_code: {scan_code} vk: {:#x} flags: {:?}", kybrdllhookstruct.vkCode, kybrdllhookstruct.flags);
    if kybrdllhookstruct.flags.contains(LLKHF_EXTENDED) {
        scan_code |= 0xE000;
    }

    // 主路径：raw scancode → Windows enum → Linux scancode
    let linux_scan_code = match scancode::Windows::try_from(scan_code) {
        Ok(win_sc) => {
            log::trace!("windows_scan: {win_sc:?}");
            match Linux::try_from(win_sc) {
                Ok(l) => Some(l),
                Err(_) => {
                    log::warn!("no Linux mapping for windows scancode {win_sc:?}");
                    None
                }
            }
        }
        Err(_) => None,
    };

    // 兜底：scancode 翻译失败 → 用 vkCode 找 modifier。命中也算合法事件，不再丢弃。
    let linux_scan_code = linux_scan_code.or_else(|| {
        let vk = kybrdllhookstruct.vkCode as u16;
        let fallback = vk_to_linux(vk);
        if let Some(l) = fallback {
            log::debug!("scancode {scan_code} 未映射，vkCode {vk:#x} 兜底 → {l:?}");
        } else {
            log::warn!("failed to translate to windows scancode: {scan_code} (vk={vk:#x})");
        }
        fallback
    })?;

    log::trace!("linux_scan: {linux_scan_code:?} state={state}");
    Some(KeyboardEvent::Key { time: 0, key: linux_scan_code as u32, state })
}

///
/// clamp point to display bounds
///
/// # Arguments
///
/// * `prev_point`: coordinates, the cursor was before entering, within bounds of a display
/// * `entry_point`: point to clamp
///
/// returns: (i32, i32), the corrected entry point
///
fn clamp_to_display_bounds(prev_point: (i32, i32), point: (i32, i32)) -> (i32, i32) {
    /* find display where movement came from */
    let display_regions = unsafe { get_display_regions() };
    let display = display_regions
        .iter()
        .find(|&d| is_within_dp_region(prev_point, d))
        .unwrap();

    /* clamp to bounds (inclusive) */
    let (x, y) = point;
    let (min_x, max_x) = (display.left, display.right - 1);
    let (min_y, max_y) = (display.top, display.bottom - 1);
    (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
}

/// 这次移动之后光标实际所在的位置：Windows 把光标限制在桌面内，`curr`（LL hook 给的
/// clamp 前坐标）落到所有屏幕之外时，光标停在 `prev` 所在屏幕的边上。
fn cursor_after(prev: (i32, i32), curr: (i32, i32), displays: &[RECT]) -> (i32, i32) {
    if in_display_region(curr, displays) {
        return curr;
    }
    match displays.iter().find(|d| is_within_dp_region(prev, d)) {
        Some(d) => (
            curr.0.clamp(d.left, d.right - 1),
            curr.1.clamp(d.top, d.bottom - 1),
        ),
        None => curr,
    }
}

unsafe fn send_blocking(event: CaptureEvent) {
    if let Some(active) = ACTIVE_CLIENT {
        block_on(async move {
            let _ = EVENT_TX.as_ref().unwrap().send((active, event)).await;
        });
    }
}

unsafe fn check_client_activation(wparam: WPARAM, lparam: LPARAM) -> bool {
    if wparam.0 != WM_MOUSEMOVE as usize {
        return ACTIVE_CLIENT.is_some();
    }
    let mouse_low_level: MSLLHOOKSTRUCT = *(lparam.0 as *const MSLLHOOKSTRUCT);
    static mut PREV_POS: Option<(i32, i32)> = None;
    let displays = get_display_regions();
    let curr_pos = (mouse_low_level.pt.x, mouse_low_level.pt.y);
    let prev_pos = PREV_POS.unwrap_or(curr_pos);
    // LL hook 的 pt 是 clamp 前的坐标：顶着边继续推时它落在屏外，光标其实停在边上。
    // "仍贴边"判定和下一帧的 prev 都得用光标真正停的位置 —— 用原始 pt 的话，边推边动
    // 每一帧都算"离开了边"，dwell 被反复取消又重来（动画一抽一抽），只有手完全停住、
    // 等 WM_TIMER 兜底才能越过去
    let here = cursor_after(prev_pos, curr_pos, displays);
    PREV_POS.replace(here);

    /* next event is the first actual event */
    let ret = ACTIVE_CLIENT.is_some();

    /* client already active, no need to check */
    if ACTIVE_CLIENT.is_some() {
        return ret;
    }

    let dwell = dwell_ms();

    // 动画用的光标位置
    let fx_pos = in_display_region(here, displays).then_some(here);
    if let Some(p) = fx_pos {
        let near = near_client_edge(p, displays).map(|(pos, d)| (fx_edge(pos), fx_rect(&d)));
        edge_fx::pointer(near, p);
    }

    // sticky-corners pending state: 鼠标已撞到 barrier 但 dwell 还没到
    if let Some((pending_pos, entry, started)) = PENDING_BARRIER {
        let still_at = at_barrier(here, displays) == Some(pending_pos);
        if !still_at {
            log::debug!("dwell cancelled (cursor left {pending_pos:?})");
            cancel_pending();
            // 继续走下面的 entered_barrier 逻辑（鼠标可能撞到别的 barrier）
        } else {
            // 仍贴边 — 鼠标 motion 路径自己检查 dwell 是否已过
            // (因为 WM_TIMER 在 message queue 里优先级低于 mouse 输入，持续移动时 timer 被饿死)
            if started.elapsed() >= std::time::Duration::from_millis(dwell) {
                let _ = KillTimer(MSG_HWND, DWELL_TIMER_ID);
                PENDING_BARRIER = None;
                if CLIENTS.contains(&pending_pos) {
                    ACTIVE_CLIENT.replace(pending_pos);
                    ENTRY_POINT = entry;
                    MOTION_ANCHOR = anchor_for_entry(entry, displays);
                    fx_post_at(fx_crossed, pending_pos, fx_pos.unwrap_or(entry), displays);
                    log::info!(
                        "BEGIN (dwell motion): pos={pending_pos:?} entry=({},{}) anchor=({},{})",
                        entry.0, entry.1, MOTION_ANCHOR.0, MOTION_ANCHOR.1
                    );
                    send_blocking(CaptureEvent::Begin);
                    warp_cursor_to(MOTION_ANCHOR);
                } else {
                    edge_fx::post(edge_fx::Event::DwellCancel);
                }
                // 激活那一帧不转发 motion（curr_pos 在边角，pt - anchor 是巨大 offset）；
                // 下一次用户输入时 cursor 已被 warp 到 anchor，delta 才是真实 raw delta。
                return false;
            }
            // dwell 还没到，继续等
            return false;
        }
    }

    /* check if mouse crossed/touches a barrier
     * dwell == 0：保持原行为 entered_barrier 严格越界检测
     * dwell > 0：兜底 at_barrier(here) — 鼠标贴边即可触发，避免
     *           LowLevelMouseProc 在某些 Win 版本拿到 post-clamp 坐标导致
     *           "越界但 entered_barrier 不 fire" 的问题
     */
    // 穿越确认余量：只对 entered_barrier 立即穿越生效，要求越过源屏边缘 >= margin px。
    // margin=0（默认）时 overshoot>=1 恒满足 → 等价原行为；at_barrier 兜底不过滤。
    let margin = enter_margin();
    let crossed = entered_barrier(prev_pos, curr_pos, displays)
        .filter(|&p| crossing_overshoot(prev_pos, curr_pos, displays, p) >= margin);
    let pos = if dwell == 0 {
        crossed
    } else {
        crossed.or_else(|| at_barrier(here, displays))
    };
    let Some(pos) = pos else {
        return ret;
    };
    if !CLIENTS.contains(&pos) {
        return ret;
    }

    // 释放冷却（re-arm）：刚切回本机后 rearm ms 内不再激活"同一侧"，防止释放瞬间
    // 贴边立刻又被吸回去。rearm=0（默认）时整段跳过，永不阻塞。
    let rearm = rearm_ms();
    if rearm > 0 {
        if let Some((rpos, when)) = LAST_RELEASE {
            if rpos == pos && when.elapsed() < std::time::Duration::from_millis(rearm) {
                log::debug!("re-arm cooldown active for {pos:?}");
                return ret;
            }
        }
    }

    // 防御：at_barrier 兜底时 prev_pos 可能在屏幕外（pre-clamp 负坐标），
    // clamp_to_display_bounds 用 prev 找 display，找不到会 unwrap panic。
    let safe_prev = if displays.iter().any(|d| is_within_dp_region(prev_pos, d)) {
        prev_pos
    } else {
        curr_pos
    };
    let entry = clamp_to_display_bounds(safe_prev, curr_pos);

    // 触发区只有边的中段：越界点离这条边的两端太近（动画会被屏幕角裁掉）就不越界。
    // at_barrier 兜底已经过滤过，这里补上 entered_barrier 立即穿越那条路径。
    if !trigger_ok(entry, pos, displays) {
        return ret;
    }

    if dwell == 0 {
        // 原行为：立即激活
        ACTIVE_CLIENT.replace(pos);
        ENTRY_POINT = entry;
        MOTION_ANCHOR = anchor_for_entry(entry, displays);
        fx_post_at(fx_crossed, pos, entry, displays);
        log::info!(
            "BEGIN (immediate): pos={pos:?} prev={prev_pos:?} curr={curr_pos:?} entry=({},{}) anchor=({},{})",
            entry.0, entry.1, MOTION_ANCHOR.0, MOTION_ANCHOR.1
        );
        send_blocking(CaptureEvent::Begin);
        warp_cursor_to(MOTION_ANCHOR);
        return ret;
    }

    // dwell > 0: 设置 pending + 启动 SetTimer (兜底鼠标静止场景) + 液滴开始被吸进边缘
    PENDING_BARRIER = Some((pos, entry, std::time::Instant::now()));
    let _ = SetTimer(MSG_HWND, DWELL_TIMER_ID, dwell as u32, None);
    fx_post_at(fx_dwell_start, pos, entry, displays);
    // 光标"化成液滴被吸走"：dwell 期间隐藏系统光标（取消时 cancel_pending 恢复，激活后保持到 Release）
    if edge_fx::enabled() {
        hide_cursor();
    }
    log::debug!("dwell pending @ {pos:?} for {dwell}ms");
    false
}

unsafe extern "system" fn mouse_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 自注入的 SetCursorPos 触发的 hook fire —— sentinel 配对吃掉，不当用户输入。
    if wparam.0 == WM_MOUSEMOVE as usize
        && INJECTED_MOTION.load(Ordering::SeqCst) > 0
    {
        INJECTED_MOTION.fetch_sub(1, Ordering::SeqCst);
        // 激活期间继续 swallow（不传给应用、不进 to_mouse_event）；
        // 未激活时让事件正常传给应用（理论上不会到这条路径，但保险起见）。
        if ACTIVE_CLIENT.is_some() {
            return LRESULT(1);
        }
        return CallNextHookEx(HHOOK::default(), ncode, wparam, lparam);
    }

    let active = check_client_activation(wparam, lparam);

    /* no client was active */
    if !active {
        return CallNextHookEx(HHOOK::default(), ncode, wparam, lparam);
    }

    /* get active client if any */
    let Some(pos) = ACTIVE_CLIENT else {
        return LRESULT(1);
    };

    /* convert to lan-mouse event */
    let Some(pointer_event) = to_mouse_event(wparam, lparam) else {
        return LRESULT(1);
    };
    let event = (pos, CaptureEvent::Input(Event::Pointer(pointer_event)));

    /* notify mainthread (drop events if sending too fast) */
    if let Err(e) = EVENT_TX.as_ref().unwrap().try_send(event) {
        log::warn!("dropped capture event (channel full / closed): {e}");
    }

    // motion 后把系统光标 warp 回 MOTION_ANCHOR：下一帧 hook 拿到的 pt - anchor 就是
    // 本帧 raw delta，避免 cursor 撞屏幕边后 pt 被 clamp 卡死。
    // sentinel 计数器保证这次 warp 触发的递归 hook fire 不被当用户输入。
    if wparam.0 == WM_MOUSEMOVE as usize {
        let mouse_low_level: MSLLHOOKSTRUCT = *(lparam.0 as *const MSLLHOOKSTRUCT);
        let pt = (mouse_low_level.pt.x, mouse_low_level.pt.y);
        if pt != MOTION_ANCHOR {
            warp_cursor_to(MOTION_ANCHOR);
        }
    }

    /* don't pass event to applications */
    LRESULT(1)
}

unsafe extern "system" fn kybrd_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    /* get active client if any */
    let Some(client) = ACTIVE_CLIENT else {
        return CallNextHookEx(HHOOK::default(), ncode, wparam, lparam);
    };

    /* convert to key event */
    let Some(key_event) = to_key_event(wparam, lparam) else {
        return LRESULT(1);
    };
    let event = (client, CaptureEvent::Input(Event::Keyboard(key_event)));

    if let Err(e) = EVENT_TX.as_ref().unwrap().try_send(event) {
        log::warn!("dropped key event (channel full / closed): {e}");
    }

    /* don't pass event to applications */
    LRESULT(1)
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    uint: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
) -> LRESULT {
    match uint {
        x if x == WM_DISPLAYCHANGE => {
            log::debug!("display resolution changed");
            DISPLAY_RESOLUTION_CHANGED = true;
        }
        x if x == WM_TIMER => {
            if wparam.0 == DWELL_TIMER_ID {
                let _ = KillTimer(hwnd, DWELL_TIMER_ID);
                try_activate_pending();
            }
        }
        _ => {}
    }
    LRESULT(1)
}

fn enumerate_displays() -> Vec<RECT> {
    unsafe {
        let mut display_rects = vec![];
        let mut devices = vec![];
        for i in 0.. {
            let mut device: DISPLAY_DEVICEW = std::mem::zeroed();
            device.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            let ret = EnumDisplayDevicesW(None, i, &mut device, EDD_GET_DEVICE_INTERFACE_NAME);
            if ret == FALSE {
                break;
            }
            if device.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0 {
                devices.push(device.DeviceName);
            }
        }
        for device in devices {
            let mut dev_mode: DEVMODEW = std::mem::zeroed();
            dev_mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            let ret = EnumDisplaySettingsW(
                PCWSTR::from_raw(&device as *const _),
                ENUM_CURRENT_SETTINGS,
                &mut dev_mode,
            );
            if ret == FALSE {
                log::warn!("no display mode");
            }

            let pos = dev_mode.Anonymous1.Anonymous2.dmPosition;
            let (x, y) = (pos.x, pos.y);
            let (width, height) = (dev_mode.dmPelsWidth, dev_mode.dmPelsHeight);

            display_rects.push(RECT {
                left: x,
                right: x + width as i32,
                top: y,
                bottom: y + height as i32,
            });
        }
        display_rects
    }
}

static mut DISPLAY_RESOLUTION_CHANGED: bool = true;

unsafe fn get_display_regions() -> &'static Vec<RECT> {
    static mut DISPLAYS: Vec<RECT> = vec![];
    if DISPLAY_RESOLUTION_CHANGED {
        DISPLAYS = enumerate_displays();
        DISPLAY_RESOLUTION_CHANGED = false;
        log::debug!("displays: {DISPLAYS:?}");
    }
    &*addr_of!(DISPLAYS)
}

fn is_within_dp_region(point: (i32, i32), display: &RECT) -> bool {
    [
        Position::Left,
        Position::Right,
        Position::Top,
        Position::Bottom,
    ]
    .iter()
    .all(|&pos| is_within_dp_boundary(point, display, pos))
}
fn is_within_dp_boundary(point: (i32, i32), display: &RECT, pos: Position) -> bool {
    let (x, y) = point;
    match pos {
        Position::Left => display.left <= x,
        Position::Right => display.right > x,
        Position::Top => display.top <= y,
        Position::Bottom => display.bottom > y,
    }
}

fn in_display_region(point: (i32, i32), displays: &[RECT]) -> bool {
    displays.iter().any(|d| is_within_dp_region(point, d))
}

/// 光标是否从源屏（prev 所在屏）在 `pos` 方向上离开了【整个虚拟桌面】。
///
/// 三个条件缺一不可：
/// 1. prev 在某块屏内 —— 有明确的源屏可参照；
/// 2. curr 越过源屏在 `pos` 方向的边缘；
/// 3. curr 没有落到别的屏上 —— 否则只是从一块屏走到相邻屏（接缝），不是越界。
///
/// 条件 3 取代了旧的 `in_bounds` 单轴全局比较：后者在错位扩展屏下会漏报，例如右屏
/// 顶边比左屏高时，从左屏顶边出去的点仍满足 `any(d.top <= y)`，被误判成还在桌面内。
fn moved_across_boundary(
    prev_pos: (i32, i32),
    curr_pos: (i32, i32),
    displays: &[RECT],
    pos: Position,
) -> bool {
    let Some(src) = displays.iter().find(|d| is_within_dp_region(prev_pos, d)) else {
        return false;
    };
    let (x, y) = curr_pos;
    let crossed = match pos {
        Position::Left => x < src.left,
        Position::Right => x >= src.right,
        Position::Top => y < src.top,
        Position::Bottom => y >= src.bottom,
    };
    crossed && !in_display_region(curr_pos, displays)
}

fn entered_barrier(
    prev_pos: (i32, i32),
    curr_pos: (i32, i32),
    displays: &[RECT],
) -> Option<Position> {
    [
        Position::Left,
        Position::Right,
        Position::Top,
        Position::Bottom,
    ]
    .into_iter()
    .find(|&pos| moved_across_boundary(prev_pos, curr_pos, displays, pos))
}

/// 光标在方向 `pos` 上越过【源屏边缘】的像素数（穿越确认余量用）。
/// 源屏 = 包含 `prev` 的 display。一次真实越界（entered_barrier 命中）该值恒 >= 1。
/// `prev` 不在任何 display 内（罕见，如 at_barrier 兜底的屏外坐标）时返回 i32::MAX —
/// 表示无法测量 → 不因余量阻塞（保持可穿越）。
fn crossing_overshoot(
    prev: (i32, i32),
    curr: (i32, i32),
    displays: &[RECT],
    pos: Position,
) -> i32 {
    let Some(d) = displays.iter().find(|d| is_within_dp_region(prev, d)) else {
        return i32::MAX;
    };
    match pos {
        Position::Left => d.left - curr.0,
        Position::Right => curr.0 - (d.right - 1),
        Position::Top => d.top - curr.1,
        Position::Bottom => curr.1 - (d.bottom - 1),
    }
}

fn get_msg() -> Option<MSG> {
    unsafe {
        let mut msg = std::mem::zeroed();
        let ret = GetMessageW(addr_of_mut!(msg), HWND::default(), 0, 0);
        match ret.0 {
            0 => None,
            x if x > 0 => Some(msg),
            _ => panic!("error in GetMessageW"),
        }
    }
}

static WINDOW_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

fn message_thread(ready_tx: mpsc::Sender<()>) {
    unsafe {
        set_event_tid(GetCurrentThreadId());
        ready_tx.send(()).expect("channel closed");
        let mouse_proc: HOOKPROC = Some(mouse_proc);
        let kybrd_proc: HOOKPROC = Some(kybrd_proc);
        let window_proc: WNDPROC = Some(window_proc);

        /* register hooks */
        let _ = SetWindowsHookExW(WH_MOUSE_LL, mouse_proc, HINSTANCE::default(), 0).unwrap();
        let _ = SetWindowsHookExW(WH_KEYBOARD_LL, kybrd_proc, HINSTANCE::default(), 0).unwrap();

        let instance = GetModuleHandleW(None).unwrap();
        let window_class: WNDCLASSW = WNDCLASSW {
            lpfnWndProc: window_proc,
            hInstance: instance.into(),
            lpszClassName: w!("lan-mouse-message-window-class"),
            ..Default::default()
        };

        if WINDOW_CLASS_REGISTERED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            /* register window class if not yet done so */
            let ret = RegisterClassW(&window_class);
            if ret == 0 {
                panic!("RegisterClassW");
            }
        }

        /* window is used to receive WM_DISPLAYCHANGE / WM_TIMER messages */
        let hwnd = CreateWindowExW(
            Default::default(),
            w!("lan-mouse-message-window-class"),
            w!("lan-mouse-msg-window"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            instance,
            None,
        )
        .expect("CreateWindowExW");
        MSG_HWND = hwnd;

        /* edge animation overlay (its own thread); LAN_MOUSE_INDICATOR_DEMO=1 plays a demo loop */
        edge_fx::init();

        /* run message loop */
        loop {
            // mouse / keybrd proc do not actually return a message
            let Some(msg) = get_msg() else {
                break;
            };
            if msg.hwnd.0.is_null() {
                /* messages sent via PostThreadMessage */
                match msg.wParam.0 {
                    x if x == EventType::Exit as usize => break,
                    x if x == EventType::Release as usize => {
                        let was = ACTIVE_CLIENT.take();
                        let to_edge = msg.lParam.0 != 0;
                        log::info!("RELEASE: was_active={was:?} to_edge={to_edge}");
                        // 记录释放方向+时刻，供 release-cooldown 判定（防止贴边瞬间重入同一侧）
                        if let Some(p) = was {
                            LAST_RELEASE = Some((p, std::time::Instant::now()));
                            // 对端从它那侧的边缘交回控制权：光标回到当初越界离开的位置，
                            // 而不是停在 MOTION_ANCHOR（屏幕中央）
                            if to_edge {
                                let back = edge_return_point(ENTRY_POINT, p, get_display_regions());
                                log::info!("cursor back to edge at ({},{})", back.0, back.1);
                                warp_cursor_to(back);
                                // 液滴从这条边冒出来、跟着光标断开
                                fx_post_at(fx_emerge, p, back, get_display_regions());
                            }
                        }
                        restore_cursor(); // 释放回 Windows 时恢复光标
                    }
                    x if x == EventType::Request as usize => {
                        let requests = {
                            let mut res = vec![];
                            let mut requests = REQUEST_BUFFER.lock().unwrap();
                            for request in requests.drain(..) {
                                res.push(request);
                            }
                            res
                        };

                        for request in requests {
                            update_clients(request)
                        }
                    }
                    _ => {}
                }
            } else {
                /* other messages for window_procs */
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

fn update_clients(request: Request) {
    match request {
        Request::Create(pos) => {
            unsafe { CLIENTS.insert(pos) };
        }
        Request::Destroy(pos) => unsafe {
            if let Some(active_pos) = ACTIVE_CLIENT {
                if pos == active_pos {
                    let _ = ACTIVE_CLIENT.take();
                }
            }
            CLIENTS.remove(&pos);
        },
    }
}

impl WindowsInputCapture {
    pub(crate) fn new() -> Self {
        unsafe {
            let (tx, rx) = channel(10);
            EVENT_TX.replace(tx);
            let (ready_tx, ready_rx) = mpsc::channel();
            let msg_thread = Some(thread::spawn(|| message_thread(ready_tx)));
            /* wait for thread to set its id */
            ready_rx.recv().expect("channel closed");
            Self {
                msg_thread,
                event_rx: rx,
                release_to_edge: false,
            }
        }
    }
}

impl Stream for WindowsInputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match ready!(self.event_rx.poll_recv(cx)) {
            None => Poll::Ready(None),
            Some(e) => Poll::Ready(Some(Ok(e))),
        }
    }
}

impl Drop for WindowsInputCapture {
    fn drop(&mut self) {
        unsafe { signal_message_thread(EventType::Exit) };
        let _ = self.msg_thread.take().unwrap().join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    /// 不裁触发区两端的 at_barrier（与显示器 DPI 无关，便于断言）
    fn bar(point: (i32, i32), displays: &[RECT]) -> Option<Position> {
        touching_barrier(point, displays, |_| 0)
    }

    /// 单屏 1920x1080
    fn single() -> Vec<RECT> {
        vec![rect(0, 0, 1920, 1080)]
    }

    /// 并排双屏：屏1 在左，屏2 在右，等高对齐
    fn side_by_side() -> Vec<RECT> {
        vec![rect(0, 0, 1920, 1080), rect(1920, 0, 3840, 1080)]
    }

    /// 错位双屏：屏2 在右，但整体下移 500px（屏1 右边缘上半段没有邻居）
    fn staggered() -> Vec<RECT> {
        vec![rect(0, 0, 1920, 1080), rect(1920, 500, 3840, 1580)]
    }

    #[test]
    fn single_display_edges_are_barriers() {
        let d = single();
        assert_eq!(bar((0, 500), &d), Some(Position::Left));
        assert_eq!(bar((1919, 500), &d), Some(Position::Right));
        assert_eq!(bar((960, 0), &d), Some(Position::Top));
        assert_eq!(bar((960, 1079), &d), Some(Position::Bottom));
        assert_eq!(bar((960, 540), &d), None);
    }

    /// 回归用例：顶着右边缘边推边上下动（LL hook 的 pt 每帧都在屏外），
    /// 光标一直停在边上，dwell 不该被当成"离开了边"而取消
    #[test]
    fn pushing_against_the_edge_keeps_touching_it() {
        let d = single();
        let mut prev = (1915, 500);
        for (dx, dy) in [(6, 2), (4, -3), (5, 1), (3, 4)] {
            let curr = (prev.0 + dx, prev.1 + dy);
            let here = cursor_after(prev, curr, &d);
            assert_eq!(here.0, 1919, "stays on the edge: {curr:?} -> {here:?}");
            assert_eq!(bar(here, &d), Some(Position::Right));
            prev = here;
        }
        // 下一次推还能判出越界（prev 在屏内），不会因为 prev 也在屏外而漏掉
        assert_eq!(entered_barrier(prev, (prev.0 + 3, prev.1), &d), Some(Position::Right));
    }

    #[test]
    fn cursor_after_follows_moves_inside_and_across_seams() {
        let d = side_by_side();
        assert_eq!(cursor_after((100, 100), (130, 90), &d), (130, 90));
        // 走过接缝到另一块屏：照常
        assert_eq!(cursor_after((1919, 500), (1925, 500), &d), (1925, 500));
        // 桌面外的角落：两个方向都夹住
        assert_eq!(cursor_after((3839, 1079), (3845, 1090), &d), (3839, 1079));
    }

    /// 回归用例：扩展屏的内侧边缘（两屏接缝）不该再触发
    #[test]
    fn seam_between_displays_is_not_a_barrier() {
        let d = side_by_side();
        // 屏2 的左边缘 == 接缝
        assert_eq!(bar((1920, 500), &d), None);
        assert_eq!(bar((1921, 500), &d), None);
        // 屏1 的右边缘 == 同一条接缝
        assert_eq!(bar((1919, 500), &d), None);
        assert_eq!(bar((1918, 500), &d), None);
    }

    #[test]
    fn outer_edges_of_multi_display_desktop_are_barriers() {
        let d = side_by_side();
        // 整个桌面的最左 / 最右
        assert_eq!(bar((0, 500), &d), Some(Position::Left));
        assert_eq!(bar((3839, 500), &d), Some(Position::Right));
        // 最上 / 最下横跨两块屏
        assert_eq!(bar((500, 0), &d), Some(Position::Top));
        assert_eq!(bar((2500, 0), &d), Some(Position::Top));
        assert_eq!(bar((500, 1079), &d), Some(Position::Bottom));
        assert_eq!(bar((2500, 1079), &d), Some(Position::Bottom));
    }

    /// 接缝方向被排除后，角落仍应命中另一个方向
    #[test]
    fn corner_falls_through_to_the_outer_direction() {
        let d = side_by_side();
        // 屏2 左上角：Left 是接缝 → 应命中 Top
        assert_eq!(bar((1920, 0), &d), Some(Position::Top));
        // 屏1 左上角：Left 是外轮廓 → Left 优先
        assert_eq!(bar((0, 0), &d), Some(Position::Left));
    }

    /// 错位摆放时，没有邻居遮挡的那一段边缘仍是外轮廓
    #[test]
    fn staggered_displays_use_per_point_probing() {
        let d = staggered();
        // 屏1 右边缘 y=100：屏2 从 y=500 才开始 → 这里外侧没有屏幕
        assert_eq!(bar((1919, 100), &d), Some(Position::Right));
        // 屏1 右边缘 y=800：屏2 覆盖到了 → 接缝
        assert_eq!(bar((1919, 800), &d), None);
        // 屏2 顶边 x=2500：上方没有屏幕（屏1 只占 x<1920）
        assert_eq!(bar((2500, 500), &d), Some(Position::Top));
    }

    /// 交回控制权的落点：在入口点基础上往屏内缩，且不再算"贴边"
    #[test]
    fn edge_return_point_moves_inside_and_off_the_barrier() {
        let d = side_by_side();
        let back = edge_return_point((3839, 500), Position::Right, &d);
        assert_eq!(back, (3831, 500));
        assert_eq!(bar(back, &d), None);
        assert_eq!(edge_return_point((0, 300), Position::Left, &d), (8, 300));
        assert_eq!(edge_return_point((2500, 0), Position::Top, &d), (2500, 8));
        assert_eq!(edge_return_point((500, 1079), Position::Bottom, &d), (500, 1071));
    }

    /// 触发区：边的两端各让出 margin，角落不再触发；中段照常
    #[test]
    fn trigger_span_trims_both_ends_of_an_edge() {
        let d = single();
        let m = |_: &RECT| 150;
        assert_eq!(touching_barrier((0, 540), &d, m), Some(Position::Left));
        assert_eq!(touching_barrier((0, 150), &d, m), Some(Position::Left));
        assert_eq!(touching_barrier((0, 149), &d, m), None);
        assert_eq!(touching_barrier((0, 929), &d, m), Some(Position::Left));
        assert_eq!(touching_barrier((0, 930), &d, m), None);
        assert_eq!(touching_barrier((1919, 1079), &d, m), None, "corner");
        assert_eq!(touching_barrier((0, 0), &d, m), None, "corner");
        assert_eq!(touching_barrier((149, 0), &d, m), None);
        assert_eq!(touching_barrier((150, 0), &d, m), Some(Position::Top));
        assert_eq!(touching_barrier((1769, 1079), &d, m), Some(Position::Bottom));
        assert_eq!(touching_barrier((1770, 1079), &d, m), None);
    }

    /// 屏幕太短时让边封顶为边长的 1/4，中间一半总能触发
    #[test]
    fn trigger_span_keeps_the_middle_half_of_short_edges() {
        let d = vec![rect(0, 0, 1920, 400)];
        let m = |_: &RECT| 1000;
        assert_eq!(touching_barrier((0, 100), &d, m), Some(Position::Left));
        assert_eq!(touching_barrier((0, 299), &d, m), Some(Position::Left));
        assert_eq!(touching_barrier((0, 99), &d, m), None);
        assert_eq!(touching_barrier((0, 300), &d, m), None);
    }

    #[test]
    fn crossing_the_seam_is_not_entering_a_barrier() {
        let d = side_by_side();
        // 屏1 → 屏2
        assert_eq!(entered_barrier((1919, 500), (1920, 500), &d), None);
        // 屏2 → 屏1
        assert_eq!(entered_barrier((1920, 500), (1919, 500), &d), None);
    }

    #[test]
    fn leaving_the_desktop_enters_a_barrier() {
        let d = side_by_side();
        assert_eq!(
            entered_barrier((0, 500), (-1, 500), &d),
            Some(Position::Left)
        );
        assert_eq!(
            entered_barrier((3839, 500), (3840, 500), &d),
            Some(Position::Right)
        );
        assert_eq!(
            entered_barrier((2500, 0), (2500, -1), &d),
            Some(Position::Top)
        );
        assert_eq!(
            entered_barrier((2500, 1079), (2500, 1080), &d),
            Some(Position::Bottom)
        );
    }

    /// 错位布局下，从屏1 顶边出去不该因为"屏2 顶边更高"而被当成还在桌面内
    #[test]
    fn staggered_top_edge_is_reported() {
        let d = vec![rect(0, 0, 1920, 1080), rect(1920, -1080, 3840, 0)];
        assert_eq!(entered_barrier((500, 0), (500, -1), &d), Some(Position::Top));
    }
}
