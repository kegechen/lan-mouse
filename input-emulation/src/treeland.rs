//! treeland（deepin V25）专用模拟后端：**键盘走 Wayland `zwp_virtual_keyboard_v1` 协议，指针走 uinput**。
//!
//! treeland 0.11 暴露 `zwp_virtual_keyboard_manager_v1`，但**没有** `zwlr_virtual_pointer_manager_v1`
//! （上游 wlroots 后端因此绑定失败），也没有可用的指针注入协议，指针只能继续走 uinput。
//!
//! 键盘改走协议的好处：
//! - virtual keyboard 由 waylib `WInputMethodHelper::handleNewVKV1` 直接 attach 到 seat，不经过
//!   `SeatManager::assignDevice` 的设备名过滤（uinput 键盘曾因设备名含 "mouse" 被整个丢弃）；
//! - 事件照样经过 treeland 的快捷键过滤与输入法（fcitx）键盘 grab，行为与物理键盘一致。
//!
//! virtual keyboard 的锁定键状态独立于物理键盘组。用 treeland 私有协议
//! `treeland_keyboard_state_notify_unstable_v1` 订阅会话的 CapsLock/NumLock：创建时同步一次
//! （否则 NumLock 默认关，远端小键盘打出的是方向键），之后会话侧（物理键盘）的变化也跟随。
//!
//! Wayland 连接断开（treeland 重启 / 注销重登）不会让后端报错退出（那样整个模拟会停到手动重启）：
//! 键盘临时退回 uinput，空闲时节流重连。

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use wayland_client::{
    backend::WaylandError,
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_keyboard, wl_registry, wl_seat},
    Connection, Dispatch, DispatchError, EventQueue, QueueHandle, WEnum,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 as VkManager,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1 as Vk,
};

use input_event::{Event, KeyboardEvent};

use crate::error::{EmulationError, TreelandEmulationCreationError, WaylandBindError};
use crate::uinput::UinputEmulation;

use super::{Emulation, EmulationHandle};

#[allow(
    dead_code,
    non_camel_case_types,
    non_upper_case_globals,
    unused_imports,
    unused_qualifications,
    clippy::all
)]
mod ksn {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!(
            "protocols/treeland-keyboard-state-notify-unstable-v1.xml"
        );
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!(
        "protocols/treeland-keyboard-state-notify-unstable-v1.xml"
    );
}

use ksn::treeland_keyboard_state_notify_manager_v1::TreelandKeyboardStateNotifyManagerV1 as KsnManager;
use ksn::treeland_keyboard_state_watcher_v1::{
    self as ksn_watcher, TreelandKeyboardStateWatcherV1 as KsnWatcher,
};

/// evdev keycodes
const KEY_CAPSLOCK: u32 = 58;
const KEY_NUMLOCK: u32 = 69;

/// xkbcommon 保证前 8 个修饰符索引固定为 Shift Lock Control Mod1..Mod5；
/// 标准布局（xkeyboard-config）里 NumLock 映射到 Mod2、Super 映射到 Mod4。
const XKB_SHIFT_MASK: u32 = 1 << 0;
const XKB_LOCK_MASK: u32 = 1 << 1;
const XKB_CTRL_MASK: u32 = 1 << 2;
const XKB_MOD1_MASK: u32 = 1 << 3;
const XKB_NUM_MASK: u32 = 1 << 4;
const XKB_MOD4_MASK: u32 = 1 << 6;

/// 修饰键 evdev 键码 → xkb 修饰符位。
///
/// wlroots 的 virtual keyboard 收到 key 请求时**不更新** xkb 状态（`update_state = false`），
/// 修饰符完全由客户端用 modifiers 请求上报；而 Windows 端采集只发按键、不发 Modifiers 事件，
/// 所以要按键码自己算 depressed。RightAlt 按 us / cn 布局视作 Alt（Mod1）。
const MODIFIER_KEYS: [(u32, u32); 8] = [
    (42, XKB_SHIFT_MASK),  // LeftShift
    (54, XKB_SHIFT_MASK),  // RightShift
    (29, XKB_CTRL_MASK),   // LeftCtrl
    (97, XKB_CTRL_MASK),   // RightCtrl
    (56, XKB_MOD1_MASK),   // LeftAlt
    (100, XKB_MOD1_MASK),  // RightAlt
    (125, XKB_MOD4_MASK),  // LeftMeta
    (126, XKB_MOD4_MASK),  // RightMeta
];

/// treeland_keyboard_state_watcher_v1：modifier 位 / watch_flag / modifier_state
const TL_MOD_CAPS: u32 = 1;
const TL_MOD_NUM: u32 = 2;
const TL_WATCH_LOCKED_AND_UNLOCKED: u32 = 1 | 2;
const TL_STATE_LOCKED: u32 = 1;

const RECONNECT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
struct VkState {
    /// 最新一次 wl_keyboard.keymap（format, fd, size）
    keymap: Option<(u32, OwnedFd, u32)>,
    /// 会话锁定状态里有变化、尚未同步到 virtual keyboard 的 xkb 位
    pending_lock_mask: u32,
    /// pending_lock_mask 这些位在会话里的目标值
    pending_lock_value: u32,
}

impl VkState {
    fn session_lock(&mut self, modifier: u32, state: u32) {
        let mask = match modifier {
            TL_MOD_CAPS => XKB_LOCK_MASK,
            TL_MOD_NUM => XKB_NUM_MASK,
            _ => return,
        };
        self.pending_lock_mask |= mask;
        if state == TL_STATE_LOCKED {
            self.pending_lock_value |= mask;
        } else {
            self.pending_lock_value &= !mask;
        }
    }
}

struct VirtualKeyboard {
    _conn: Connection,
    queue: EventQueue<VkState>,
    state: VkState,
    keyboard: Vk,
    _watcher: Option<KsnWatcher>,
    /// 上传给 virtual keyboard 的 keymap fd，保持到连接结束
    _keymap_fd: OwnedFd,
    /// 当前施加在 virtual keyboard 上的 xkb locked 掩码（自行跟踪：lan-mouse 离开时的
    /// Modifiers 全 0 复位不能把 NumLock/CapsLock 一起清掉）
    locked: u32,
    /// MODIFIER_KEYS 中当前按下的键（按下标的位图）
    held_modifiers: u8,
    /// 上一次发给 compositor 的 (depressed, latched, locked)，没变化就不重发
    sent: (u32, u32, u32),
    /// 远端当前按下未松开的键。Windows 低级键盘钩子在按住时会连发 key-down，这里去重：
    /// 重复的 press 不转发（uinput 由内核去重；virtual keyboard 不去重的话应用会在自身的
    /// 客户端重复之外再多打一份字符）。全部松开时才同步会话锁定状态，免得覆盖正按着的修饰键。
    pressed: Vec<u32>,
}

impl VirtualKeyboard {
    fn connect() -> Result<Self, TreelandEmulationCreationError> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<VkState>(&conn)?;
        let qh = queue.handle();

        let is_treeland = globals
            .contents()
            .with_list(|list| list.iter().any(|g| g.interface.starts_with("treeland_")));
        if !is_treeland {
            return Err(TreelandEmulationCreationError::NotTreeland);
        }

        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=8, ())
            .map_err(|e| WaylandBindError::new(e, "wl_seat"))?;
        let vkm: VkManager = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| WaylandBindError::new(e, "virtual-keyboard-unstable-v1"))?;
        let ksnm: Option<KsnManager> = globals.bind(&qh, 1..=1, ()).ok();

        let mut state = VkState::default();
        // 第 1 次 roundtrip 收 wl_seat.capabilities 并发出 get_keyboard，第 2 次收 wl_keyboard.keymap
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        let Some((format, keymap_fd, size)) = state.keymap.take() else {
            return Err(TreelandEmulationCreationError::NoKeymap);
        };

        let keyboard = vkm.create_virtual_keyboard(&seat, &qh, ());
        keyboard.keymap(format, keymap_fd.as_fd(), size);

        let watcher = ksnm.as_ref().map(|m| {
            let w = m.get_keyboard_state_watcher(Some(&seat), &qh, ());
            w.set_modifiers(TL_MOD_CAPS | TL_MOD_NUM);
            w.set_flags(TL_WATCH_LOCKED_AND_UNLOCKED);
            w.apply();
            w
        });
        // 收 current_state；同时确认 compositor 已接受 create_virtual_keyboard + keymap（无协议错误）
        queue.roundtrip(&mut state)?;

        let mut vk = Self {
            _conn: conn,
            queue,
            state,
            keyboard,
            _watcher: watcher,
            _keymap_fd: keymap_fd,
            locked: 0,
            held_modifiers: 0,
            sent: (0, 0, 0),
            pressed: Vec::new(),
        };
        vk.sync_session_locks();
        vk.queue.flush()?;
        log::info!(
            "treeland: virtual keyboard ready (lock-state sync: {}, locked mask {:#x})",
            if vk._watcher.is_some() {
                "treeland_keyboard_state_notify"
            } else {
                "unavailable"
            },
            vk.locked
        );
        Ok(vk)
    }

    /// 非阻塞地读取并分发已到达的事件（会话锁定状态变化等）
    fn pump(&mut self) -> Result<(), DispatchError> {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(DispatchError::Backend(e)),
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }

    fn sync_session_locks(&mut self) {
        let mask = std::mem::take(&mut self.state.pending_lock_mask);
        if mask == 0 {
            return;
        }
        let locked = (self.locked & !mask) | (self.state.pending_lock_value & mask);
        if locked != self.locked {
            log::debug!("treeland: sync session lock state {:#x} -> {locked:#x}", self.locked);
            self.locked = locked;
            let held = self.held_depressed();
            self.update_modifiers(held, 0);
        }
    }

    /// 由当前按住的修饰键算出的 depressed 掩码
    fn held_depressed(&self) -> u32 {
        MODIFIER_KEYS
            .iter()
            .enumerate()
            .filter(|(i, _)| self.held_modifiers & (1 << i) != 0)
            .fold(0, |acc, (_, &(_, mask))| acc | mask)
    }

    /// 修饰符状态有变化时才发 modifiers 请求。lan-mouse 离开时（release_keys）先逐个松开按键、
    /// 再发一次全 0 Modifiers 复位；那一次与已发状态相同会被跳过，免得 treeland 再把 seat 的当前
    /// 键盘切到 virtual keyboard、给焦点窗口多推一次 keymap。
    fn update_modifiers(&mut self, depressed: u32, latched: u32) {
        let next = (depressed, latched, self.locked);
        if next != self.sent {
            self.sent = next;
            self.keyboard.modifiers(depressed, latched, self.locked, 0);
        }
    }

    fn send(&mut self, event: KeyboardEvent) -> Result<(), DispatchError> {
        self.pump()?;
        match event {
            KeyboardEvent::Key { time, key, state } => {
                if state != 0 && self.pressed.contains(&key) {
                    return Ok(()); // 自动重复，交给应用的客户端重复
                }
                if self.pressed.is_empty() {
                    self.sync_session_locks();
                }
                // 与物理键盘一致：先发 key，再发由它引起的修饰符变化
                self.keyboard.key(time, key, state as u32);
                let modifier = MODIFIER_KEYS.iter().position(|&(k, _)| k == key);
                if state != 0 {
                    self.pressed.push(key);
                    match key {
                        KEY_CAPSLOCK => self.locked ^= XKB_LOCK_MASK,
                        KEY_NUMLOCK => self.locked ^= XKB_NUM_MASK,
                        _ => {}
                    }
                    if let Some(i) = modifier {
                        self.held_modifiers |= 1 << i;
                    }
                } else {
                    self.pressed.retain(|&k| k != key);
                    if let Some(i) = modifier {
                        self.held_modifiers &= !(1 << i);
                    }
                }
                let held = self.held_depressed();
                self.update_modifiers(held, 0);
            }
            KeyboardEvent::Modifiers {
                depressed, latched, ..
            } => {
                // 来自会发 Modifiers 的采集端（Linux / macOS）；与按键推算的 depressed 合并。
                // 锁定位一律保留自己跟踪的值，免得把 NumLock/CapsLock 清掉。
                let held = self.held_depressed();
                self.update_modifiers(depressed | held, latched);
            }
        }
        match self.queue.flush() {
            Ok(()) => Ok(()),
            // 发送缓冲满：数据仍留在缓冲里，下次 flush 再发
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                log::warn!("treeland: wayland socket busy, keyboard event delayed");
                Ok(())
            }
            Err(e) => Err(DispatchError::Backend(e)),
        }
    }

    fn destroy(self) {
        self.keyboard.destroy();
        let _ = self.queue.flush();
    }
}

pub(crate) struct TreelandEmulation {
    uinput: UinputEmulation,
    vk: Option<VirtualKeyboard>,
    last_connect_attempt: Instant,
    /// 兜底走 uinput 时按下未松开的键；非空时不重连，免得松开事件改走 virtual keyboard 导致 uinput 卡键
    /// （用集合而非计数：按住时的连发 key-down 不能让它永远降不到空）
    uinput_pressed: Vec<u32>,
}

impl TreelandEmulation {
    pub(crate) fn new() -> Result<Self, TreelandEmulationCreationError> {
        // 先探测 virtual keyboard：非 treeland 会话（dde-kwin 等）在这里就失败，不会多建一个 uinput 设备
        let vk = match VirtualKeyboard::connect() {
            Ok(vk) => Some(vk),
            // seat 当前没有活动键盘时 compositor 不发 keymap（典型：上一个 lan-mouse 的 virtual keyboard
            // 刚随进程销毁，之后还没人按过键）。键盘先走 uinput；第一下按键让 seat 有了当前键盘，
            // 之后空闲时的重连就能拿到 keymap 切回协议。
            Err(TreelandEmulationCreationError::NoKeymap) => {
                log::info!(
                    "treeland: seat has no active keyboard yet (no keymap), \
                     keyboard via uinput until it can be created"
                );
                None
            }
            Err(e) => return Err(e),
        };
        // uinput 负责指针；键盘能力保留，作为 Wayland 连接断开时的兜底
        let uinput = UinputEmulation::new()?;
        Ok(Self {
            uinput,
            vk,
            last_connect_attempt: Instant::now(),
            uinput_pressed: Vec::new(),
        })
    }

    fn try_reconnect(&mut self) {
        if self.vk.is_some()
            || !self.uinput_pressed.is_empty()
            || self.last_connect_attempt.elapsed() < RECONNECT_INTERVAL
        {
            return;
        }
        self.last_connect_attempt = Instant::now();
        match VirtualKeyboard::connect() {
            Ok(vk) => {
                log::info!("treeland: virtual keyboard reconnected");
                self.vk = Some(vk);
            }
            Err(e) => log::debug!("treeland: virtual keyboard reconnect failed: {e}"),
        }
    }
}

#[async_trait]
impl Emulation for TreelandEmulation {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        let Event::Keyboard(kev) = event else {
            return self.uinput.consume(event, handle).await;
        };

        self.try_reconnect();
        if let Some(vk) = self.vk.as_mut() {
            match vk.send(kev) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    log::warn!("treeland: virtual keyboard lost ({e}), falling back to uinput keyboard");
                    self.vk = None;
                    self.last_connect_attempt = Instant::now();
                }
            }
        }

        if let KeyboardEvent::Key { key, state, .. } = kev {
            if state != 0 {
                if !self.uinput_pressed.contains(&key) {
                    self.uinput_pressed.push(key);
                }
            } else {
                self.uinput_pressed.retain(|&k| k != key);
            }
        }
        self.uinput.consume(event, handle).await
    }

    async fn create(&mut self, _: EmulationHandle) {}
    async fn destroy(&mut self, _: EmulationHandle) {}

    async fn terminate(&mut self) {
        if let Some(vk) = self.vk.take() {
            vk.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for VkState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for VkState {
    fn event(
        _: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Keyboard) {
                seat.get_keyboard(qh, ());
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for VkState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            state.keymap = Some((u32::from(format), fd, size));
        }
    }
}

impl Dispatch<KsnWatcher, ()> for VkState {
    fn event(
        state: &mut Self,
        _: &KsnWatcher,
        event: ksn_watcher::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ksn_watcher::Event::CurrentState { modifier, state: s }
            | ksn_watcher::Event::StateChanged { modifier, state: s } => {
                state.session_lock(modifier, s)
            }
        }
    }
}

delegate_noop!(VkState: Vk);
delegate_noop!(VkState: VkManager);
delegate_noop!(VkState: KsnManager);
