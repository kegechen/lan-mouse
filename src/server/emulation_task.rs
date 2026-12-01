use local_channel::mpsc::{Receiver, Sender};
use std::{net::SocketAddr, time::Instant};

use lan_mouse_proto::ProtoEvent;
use tokio::task::JoinHandle;

use lan_mouse_ipc::ClientHandle;

use crate::{client::ClientManager, server::State};
use input_emulation::{self, EmulationError, EmulationHandle, InputEmulation, InputEmulationError};
use lan_mouse_ipc::Status;

use super::{network_task::NetworkError, Server};

#[derive(Clone, Debug)]
pub(crate) enum EmulationRequest {
    /// create a new client
    Create(EmulationHandle),
    /// destroy a client
    Destroy(EmulationHandle),
    /// input emulation must release keys for client
    ReleaseKeys(ClientHandle),
}

pub(crate) fn new(
    server: Server,
    emulation_rx: Receiver<EmulationRequest>,
    udp_rx: Receiver<Result<(ProtoEvent, SocketAddr), NetworkError>>,
    sender_tx: Sender<(ProtoEvent, SocketAddr)>,
) -> JoinHandle<()> {
    let emulation_task = emulation_task(server, emulation_rx, udp_rx, sender_tx);
    tokio::task::spawn_local(emulation_task)
}

async fn emulation_task(
    server: Server,
    mut rx: Receiver<EmulationRequest>,
    mut udp_rx: Receiver<Result<(ProtoEvent, SocketAddr), NetworkError>>,
    sender_tx: Sender<(ProtoEvent, SocketAddr)>,
) {
    loop {
        if let Err(e) = do_emulation(&server, &mut rx, &mut udp_rx, &sender_tx).await {
            log::warn!("input emulation exited: {e}");
        }
        server.set_emulation_status(Status::Disabled);
        if server.is_cancelled() {
            break;
        }

        // allow cancellation
        loop {
            tokio::select! {
                _ = rx.recv() => continue, /* need to ignore requests here! */
                _ = server.emulation_notified() => break,
                _ = server.cancelled() => return,
            }
        }
    }
}

async fn do_emulation(
    server: &Server,
    rx: &mut Receiver<EmulationRequest>,
    udp_rx: &mut Receiver<Result<(ProtoEvent, SocketAddr), NetworkError>>,
    sender_tx: &Sender<(ProtoEvent, SocketAddr)>,
) -> Result<(), InputEmulationError> {
    let backend = server.config.emulation_backend.map(|b| b.into());
    log::info!("creating input emulation...");
    let mut emulation = tokio::select! {
        r = InputEmulation::new(backend) => r?,
        _ = server.cancelled() => return Ok(()),
    };

    server.set_emulation_status(Status::Enabled);

    // add clients
    for handle in server.active_clients() {
        emulation.create(handle).await;
    }

    let res = do_emulation_session(server, &mut emulation, rx, udp_rx, sender_tx).await;
    emulation.terminate().await; // manual drop
    res
}

async fn do_emulation_session(
    server: &Server,
    emulation: &mut InputEmulation,
    rx: &mut Receiver<EmulationRequest>,
    udp_rx: &mut Receiver<Result<(ProtoEvent, SocketAddr), NetworkError>>,
    sender_tx: &Sender<(ProtoEvent, SocketAddr)>,
) -> Result<(), InputEmulationError> {
    let mut last_ignored = None;

    loop {
        tokio::select! {
            udp_event = udp_rx.recv() => {
                let udp_event = match udp_event {
                    Some(Ok(e)) => e,
                    Some(Err(e)) => {
                        log::warn!("network error: {e}");
                        continue;
                    }
                    None => break Ok(()), /* channel closed → clean exit */
                };
                handle_incoming_event(server, emulation, sender_tx, &mut last_ignored, udp_event).await?;
            }
            emulate_event = rx.recv() => {
                match emulate_event {
                    Some(EmulationRequest::Create(h)) => { let _ = emulation.create(h).await; },
                    Some(EmulationRequest::Destroy(h)) => emulation.destroy(h).await,
                    Some(EmulationRequest::ReleaseKeys(c)) => emulation.release_keys(c).await?,
                    None => break Ok(()), /* channel closed → clean exit */
                }
            }
            _ = server.notifies.cancel.cancelled() => break Ok(()),
        }
    }
}

async fn handle_incoming_event(
    server: &Server,
    emulate: &mut InputEmulation,
    sender_tx: &Sender<(ProtoEvent, SocketAddr)>,
    last_ignored: &mut Option<SocketAddr>,
    event: (ProtoEvent, SocketAddr),
) -> Result<(), EmulationError> {
    let (event, addr) = event;

    log::trace!("{:20} <-<-<-<------ {addr}", event.to_string());

    // get client handle for addr
    let Some(handle) =
        activate_client_if_exists(&mut server.client_manager.borrow_mut(), addr, last_ignored)
    else {
        return Ok(());
    };

    let edge_return = server.config.edge_return_only;
    match (event, addr) {
        (ProtoEvent::Pong, _) => { /* ignore pong events */ }
        (ProtoEvent::Ping, addr) => {
            let _ = sender_tx.send((ProtoEvent::Pong, addr));
        }
        (ProtoEvent::Leave(_), _) => {
            log::info!("got Leave from {addr} → release_keys");
            if edge_return {
                server.edge_return.borrow_mut().left(handle);
            }
            emulate.release_keys(handle).await?
        }
        (ProtoEvent::Ack(_), _) if edge_return => {
            // never sending in this mode: an Ack confirms that we handed control back
            if server.edge_return.borrow_mut().acked(handle) {
                log::info!("got Ack from {addr} → control handed back");
            }
        }
        (ProtoEvent::Ack(_), _) => {
            log::info!("got Ack from {addr} → state=Sending");
            server.set_state(State::Sending)
        }
        (ProtoEvent::Enter(serial), _) => {
            log::info!("got Enter from {addr} → state=Receiving (this releases pointer back to Windows)");
            // 对端每个事件都会重发 Enter 直到收到 Ack：只有第一次算"控制权到了这边"
            let fresh = if edge_return {
                server.edge_return.borrow_mut().entered(handle, Instant::now())
            } else {
                !matches!(server.get_state(), State::Receiving)
            };
            if fresh {
                // 液滴从朝向对端的那条边冒出来（光标离边太远就不播）
                let pos = server.client_manager.borrow().get(handle).map(|(c, _)| c.pos);
                if let Some(pos) = pos {
                    edge_fx::post(edge_fx::Event::Emerge {
                        edge: super::fx_edge(pos),
                        at: None,
                    });
                }
                if serial == FORCE_RETURN_SERIAL {
                    notify_force_return(addr.ip());
                }
            }
            if serial == FORCE_RETURN_SERIAL {
                // 强制切回包来自远端脚本的临时 UDP 端口：不要用临时端口覆盖对端守护进程端口
                if let Some((c, s)) = server.client_manager.borrow_mut().get_mut(handle) {
                    s.active_addr = Some(SocketAddr::new(addr.ip(), c.port));
                }
            }
            server.set_state(State::Receiving);
            let _ = sender_tx.send((ProtoEvent::Ack(0), addr));
        }
        (ProtoEvent::Input(e), _) => {
            if let State::Receiving = server.get_state() {
                log::trace!("{event} => emulate");
                emulate.consume(e, handle).await?;
                let has_pressed_keys = emulate.has_pressed_keys(handle);
                server.update_pressed_keys(handle, has_pressed_keys);
                if has_pressed_keys {
                    server.restart_ping_timer();
                }
                // still receiving input after handing control back: the peer
                // missed our Enter (UDP), so send it again
                if edge_return
                    && server
                        .edge_return
                        .borrow_mut()
                        .input(handle, &e, Instant::now())
                {
                    log::info!("still getting input from {addr} after handing back → resending Enter");
                    let _ = sender_tx.send((ProtoEvent::Enter(0), addr));
                }
            }
        }
    }
    Ok(())
}

fn activate_client_if_exists(
    client_manager: &mut ClientManager,
    addr: SocketAddr,
    last_ignored: &mut Option<SocketAddr>,
) -> Option<ClientHandle> {
    let Some(handle) = client_manager.get_client(addr) else {
        // log ignored if it is the first event from the client in a series
        if last_ignored.is_none() || last_ignored.is_some() && last_ignored.unwrap() != addr {
            log::warn!("ignoring events from client {addr}");
            last_ignored.replace(addr);
        }
        return None;
    };
    // next event can be logged as ignored again
    last_ignored.take();

    let (_, client_state) = client_manager.get_mut(handle)?;

    // reset ttl for client
    client_state.alive = true;
    // mark that we heard from this client this keepalive round
    client_state.responded = true;
    // set addr as new default for this client
    client_state.active_addr = Some(addr);
    Some(handle)
}

/// Magic serial sent by remote `lan-mouse-disconnect.sh` ("LMFR") so the local
/// Windows host knows the cursor was force-returned via remote hotkey and can
/// show a local desktop notification.
const FORCE_RETURN_SERIAL: u32 = 0x4C4D_4652;

#[cfg(not(windows))]
fn notify_force_return(_peer: std::net::IpAddr) {}

#[cfg(windows)]
fn notify_force_return(peer: std::net::IpAddr) {
    use std::{ffi::c_void, ptr, thread, time::Duration};

    const HWND_MESSAGE: *mut c_void = -3isize as *mut c_void;
    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_DELETE: u32 = 0x0000_0002;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const NIF_INFO: u32 = 0x0000_0010;
    const NIIF_INFO: u32 = 0x0000_0001;
    const NIIF_NOSOUND: u32 = 0x0000_0010;
    const IDI_INFORMATION: *const u16 = 32516 as *const u16;

    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        hwnd: *mut c_void,
        uid: u32,
        uflags: u32,
        ucallback_message: u32,
        hicon: *mut c_void,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        utimeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: [u8; 16],
        hballoon_icon: *mut c_void,
    }

    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            hwnd_parent: *mut c_void,
            hmenu: *mut c_void,
            hinstance: *mut c_void,
            lpparam: *mut c_void,
        ) -> *mut c_void;
        fn DestroyWindow(hwnd: *mut c_void) -> i32;
        fn LoadIconW(hinstance: *mut c_void, lp_icon_name: *const u16) -> *mut c_void;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NotifyIconDataW) -> i32;
    }

    fn copy_wide(dst: &mut [u16], s: &str) {
        let mut i = 0;
        for u in s.encode_utf16() {
            if i + 1 >= dst.len() {
                break;
            }
            dst[i] = u;
            i += 1;
        }
        dst[i] = 0;
    }

    let _ = thread::Builder::new()
        .name("lan-mouse-toast".into())
        .spawn(move || unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if hwnd.is_null() {
                return;
            }
            let mut nid: NotifyIconDataW = std::mem::zeroed();
            nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
            nid.hwnd = hwnd;
            nid.uid = 1;
            nid.uflags = NIF_ICON | NIF_TIP | NIF_INFO;
            nid.hicon = LoadIconW(ptr::null_mut(), IDI_INFORMATION);
            copy_wide(&mut nid.sz_tip, "lan-mouse");
            copy_wide(&mut nid.sz_info_title, "lan-mouse");
            copy_wide(
                &mut nid.sz_info,
                &format!("已从 {peer} 强制切回本机（远端已重置，可继续使用）"),
            );
            nid.dw_info_flags = NIIF_INFO | NIIF_NOSOUND;
            nid.utimeout_or_version = 3000;
            if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
                thread::sleep(Duration::from_millis(4000));
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            DestroyWindow(hwnd);
        });
}
