//! Wayland 剪贴板变化计数（`#[cfg(unix)]`）。
//!
//! 文字每轮直接 `wl-paste` 读，几百字节，代价很小；图片动辄几 MB，每 500ms 全量读一遍再解码
//! 就太浪费了。这里用 wlr data-control 监听 `selection` 事件：剪贴板每换一次内容计数加一，
//! 图片轮询只在计数变了以后才去读。
//!
//! 合成器没有 data-control、不在 Wayland 会话，或者合成器重启导致连接断开时，`current()`
//! 返回 `None`，调用方退回到每轮都读（再靠原始字节 hash 跳过重复解码）。断线后每 2 秒重连。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use wayland_client::{
    delegate_noop, event_created_child,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_registry, wl_seat},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
};

pub struct SelectionWatch {
    seq: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
}

impl SelectionWatch {
    /// 起后台线程监听剪贴板变化。
    pub fn spawn() -> Self {
        let seq = Arc::new(AtomicU64::new(0));
        let alive = Arc::new(AtomicBool::new(false));
        let (s, a) = (seq.clone(), alive.clone());
        if let Err(e) = std::thread::Builder::new()
            .name("wl-watch".into())
            .spawn(move || run(s, a))
        {
            log::warn!("spawn clipboard watch thread: {e}");
        }
        Self { seq, alive }
    }

    /// 剪贴板变化计数；监听不可用时 `None`（调用方每轮都要读）。
    pub fn current(&self) -> Option<u64> {
        self.alive
            .load(Ordering::Acquire)
            .then(|| self.seq.load(Ordering::Acquire))
    }
}

fn run(seq: Arc<AtomicU64>, alive: Arc<AtomicBool>) {
    let mut reported = false;
    loop {
        let r = watch_once(&seq, &alive);
        alive.store(false, Ordering::Release);
        match r {
            Ok(()) => log::debug!("clipboard watch: data device finished; reconnecting"),
            Err(e) if !reported => {
                log::info!("clipboard watch unavailable ({e}); images are re-read every poll");
                reported = true;
            }
            Err(e) => log::debug!("clipboard watch: {e}"),
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn watch_once(seq: &Arc<AtomicU64>, alive: &AtomicBool) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?;
    let (globals, mut queue) =
        registry_queue_init::<Watch>(&conn).map_err(|e| format!("wayland registry: {e}"))?;
    let qh = queue.handle();
    let manager: ZwlrDataControlManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .map_err(|e| format!("zwlr_data_control_manager_v1: {e}"))?;
    let seat: wl_seat::WlSeat = globals
        .bind(&qh, 1..=7, ())
        .map_err(|e| format!("wl_seat: {e}"))?;
    let device = manager.get_data_device(&seat, &qh, ());
    let mut state = Watch {
        seq: seq.clone(),
        current: None,
        finished: false,
    };
    // 首个 selection 事件（当前剪贴板）在这次往返里到达，计数随之加一，
    // 重连后图片轮询因此会重读一次，不会漏掉断线期间的变化
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("wayland roundtrip: {e}"))?;
    if !alive.swap(true, Ordering::AcqRel) {
        log::debug!("clipboard watch active");
    }
    while !state.finished {
        queue
            .blocking_dispatch(&mut state)
            .map_err(|e| format!("wayland dispatch: {e}"))?;
    }
    if let Some(offer) = state.current.take() {
        offer.destroy();
    }
    device.destroy();
    manager.destroy();
    let _ = conn.flush();
    Ok(())
}

struct Watch {
    seq: Arc<AtomicU64>,
    /// 当前剪贴板的 offer；换新的时销毁旧的，免得对象越积越多
    current: Option<ZwlrDataControlOfferV1>,
    finished: bool,
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for Watch {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.seq.fetch_add(1, Ordering::AcqRel);
                if let Some(old) = std::mem::replace(&mut state.current, id) {
                    if Some(&old) != state.current.as_ref() {
                        old.destroy();
                    }
                }
            }
            // 只关心 CLIPBOARD，PRIMARY（选中即复制）的 offer 直接扔掉
            zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            zwlr_data_control_device_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(Watch, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Watch {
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

delegate_noop!(Watch: ignore wl_seat::WlSeat);
delegate_noop!(Watch: ignore ZwlrDataControlOfferV1);
delegate_noop!(Watch: ZwlrDataControlManagerV1);
