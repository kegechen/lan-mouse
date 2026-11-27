//! Linux 接收侧：把文件列表放上本机剪贴板（`#[cfg(unix)]`）。
//!
//! 文件管理器粘贴需要的类型不止一种：通用的 `text/uri-list`，以及 deepin 文件管理器
//! 判断「复制/剪切」用的 `x-special/gnome-copied-files`（只给 uri-list 时 dde-file-manager
//! 6.6 粘贴无反应）。`wl-copy` 一次只能提供一种类型，所以这里直接用 wlr data-control
//! 协议自己当剪贴板数据源，同时提供两种；后台进程无需键盘焦点。
//!
//! 数据源要一直在线应答粘贴请求，直到别人接管剪贴板（`cancelled`）：每次放剪贴板起一条
//! 专用线程泵 Wayland 事件。deepin 剪贴板守护会立刻读走全部类型并转存，之后线程即退出。
//!
//! 合成器没有 data-control（或不在 Wayland 会话）时退回 xclip / wl-copy，只给
//! `x-special/gnome-copied-files` 一种。

use std::io::Write;
use std::path::PathBuf;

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
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use crate::file::incoming::clipboard_payloads;

const MIME_URI_LIST: &str = "text/uri-list";
const MIME_GNOME: &str = "x-special/gnome-copied-files";

/// 把一组本地路径作为「复制的文件」放上剪贴板。
pub fn write_clipboard_files(paths: &[PathBuf]) -> Result<(), String> {
    let (uri_list, gnome) = clipboard_payloads(paths);
    let native = set_selection(vec![
        (MIME_URI_LIST.to_string(), uri_list.into_bytes()),
        (MIME_GNOME.to_string(), gnome.clone().into_bytes()),
    ]);
    match native {
        Ok(()) => Ok(()),
        Err(e) => {
            log::debug!("data-control selection failed ({e}); falling back to xclip/wl-copy");
            let bytes = gnome.as_bytes();
            let r1 = crate::clipboard_text::unix_write_via(
                "xclip",
                &["-selection", "clipboard", "-t", MIME_GNOME, "-i"],
                bytes,
            );
            let r2 = crate::clipboard_text::unix_write_via("wl-copy", &["-t", MIME_GNOME], bytes);
            if r1.is_ok() || r2.is_ok() {
                Ok(())
            } else {
                Err(format!("data-control: {e}; xclip: {r1:?}; wl-copy: {r2:?}"))
            }
        }
    }
}

struct State {
    payloads: Vec<(String, Vec<u8>)>,
    cancelled: bool,
}

/// 用 data-control 设置剪贴板（多 MIME 类型），起后台线程持续应答直到被别人接管。
pub fn set_selection(payloads: Vec<(String, Vec<u8>)>) -> Result<(), String> {
    std::env::var_os("WAYLAND_DISPLAY").ok_or("WAYLAND_DISPLAY not set")?;
    let conn = Connection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&conn).map_err(|e| format!("wayland registry: {e}"))?;
    let qh = queue.handle();
    let manager: ZwlrDataControlManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .map_err(|e| format!("zwlr_data_control_manager_v1: {e}"))?;
    let seat: wl_seat::WlSeat = globals
        .bind(&qh, 1..=7, ())
        .map_err(|e| format!("wl_seat: {e}"))?;
    let device = manager.get_data_device(&seat, &qh, ());
    let source = manager.create_data_source(&qh, ());
    for (mime, _) in &payloads {
        source.offer(mime.clone());
    }
    device.set_selection(Some(&source));
    let mut state = State {
        payloads,
        cancelled: false,
    };
    // 确认请求已送达；期间剪贴板守护可能已经读完并接管（cancelled），也算成功
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("wayland roundtrip: {e}"))?;
    std::thread::Builder::new()
        .name("wl-selection".into())
        .spawn(move || {
            while !state.cancelled {
                if let Err(e) = queue.blocking_dispatch(&mut state) {
                    log::debug!("wl-selection dispatch ended: {e}");
                    break;
                }
            }
            source.destroy();
            device.destroy();
            manager.destroy();
            let _ = conn.flush();
        })
        .map_err(|e| format!("spawn wl-selection thread: {e}"))?;
    Ok(())
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                if let Some((_, data)) = state.payloads.iter().find(|(m, _)| *m == mime_type) {
                    let mut f = std::fs::File::from(fd);
                    if let Err(e) = f.write_all(data) {
                        log::debug!("wl-selection: write {mime_type}: {e}");
                    }
                }
            }
            zwlr_data_control_source_v1::Event::Cancelled => state.cancelled = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        _: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    // 设备会把当前剪贴板以新 offer 对象报上来；我们不读，但必须能建出这个对象
    event_created_child!(State, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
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

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore ZwlrDataControlOfferV1);
delegate_noop!(State: ZwlrDataControlManagerV1);
