use futures::StreamExt;
use input_event::{Event, KeyboardEvent};
use lan_mouse_proto::ProtoEvent;
use local_channel::mpsc::{Receiver, Sender};
use std::{
    collections::HashSet,
    net::SocketAddr,
    time::{Duration, Instant},
};

use tokio::{process::Command, task::JoinHandle};

use input_capture::{
    self, CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
};

use crate::server::State;
use lan_mouse_ipc::{ClientHandle, Status};

use super::{
    edge_return::{DwellEnd, DwellStart, FxAt, Refusal},
    Server,
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum CaptureRequest {
    /// capture must release the mouse
    Release,
    /// add a capture client
    Create(CaptureHandle, Position),
    /// destory a capture client
    Destroy(CaptureHandle),
}

pub(crate) fn new(
    server: Server,
    capture_rx: Receiver<CaptureRequest>,
    udp_send: Sender<(ProtoEvent, SocketAddr)>,
) -> JoinHandle<()> {
    let backend = server.config.capture_backend.map(|b| b.into());
    tokio::task::spawn_local(capture_task(server, backend, udp_send, capture_rx))
}

/// First retry after a running capture lost its compositor connection.
const RECONNECT_MIN: Duration = Duration::from_secs(1);
/// Retries while the compositor is not back yet back off up to this.
const RECONNECT_MAX: Duration = Duration::from_secs(10);

async fn capture_task(
    server: Server,
    backend: Option<input_capture::Backend>,
    sender_tx: Sender<(ProtoEvent, SocketAddr)>,
    mut notify_rx: Receiver<CaptureRequest>,
) {
    // Some(delay) while reconnecting on our own
    let mut reconnect: Option<Duration> = None;
    loop {
        let mut established = false;
        let result =
            do_capture(backend, &server, &sender_tx, &mut notify_rx, &mut established).await;
        server.set_capture_status(Status::Disabled);
        if server.is_cancelled() {
            break;
        }

        reconnect = match (&result, reconnect) {
            // the connection of a running capture broke (e.g. the compositor restarted):
            // nobody would re-enable it by hand, edge barriers would just be gone
            (Err(InputCaptureError::Capture(CaptureError::Io(e))), _) if established => {
                log::warn!(
                    "input capture lost its connection ({e}), reconnecting in {RECONNECT_MIN:?}"
                );
                Some(RECONNECT_MIN)
            }
            // compositor not accepting connections yet
            (Err(e @ InputCaptureError::Create(_)), Some(delay)) => {
                let delay = (delay * 2).min(RECONNECT_MAX);
                log::debug!("input capture reconnect failed ({e}), next try in {delay:?}");
                Some(delay)
            }
            (Err(e), _) => {
                log::warn!("input capture exited: {e}");
                None
            }
            (Ok(()), _) => None,
        };

        // allow cancellation
        let retry = tokio::time::sleep(reconnect.unwrap_or_default());
        tokio::pin!(retry);
        loop {
            tokio::select! {
                _ = notify_rx.recv() => continue, /* need to ignore requests here! */
                _ = server.capture_enabled() => break,
                _ = &mut retry, if reconnect.is_some() => break,
                _ = server.cancelled() => return,
            }
        }
    }
}

/// `established` is set once the capture backend is up, so the caller can tell a
/// broken connection from a backend that could not be created at all.
async fn do_capture(
    backend: Option<input_capture::Backend>,
    server: &Server,
    sender_tx: &Sender<(ProtoEvent, SocketAddr)>,
    notify_rx: &mut Receiver<CaptureRequest>,
    established: &mut bool,
) -> Result<(), InputCaptureError> {
    /* allow cancelling capture request */
    let mut capture = tokio::select! {
        r = InputCapture::new(backend) => r?,
        _ = server.cancelled() => return Ok(()),
    };

    *established = true;
    log::info!("input capture up");
    server.set_capture_status(Status::Enabled);

    let edge_return = server.config.edge_return_only;
    let passive = edge_return && capture.set_passive(true);
    if passive {
        log::info!("edge_return_only: passive edge barriers, reaching one hands control back to the peer driving this device");
    } else if edge_return {
        log::warn!("edge_return_only: this capture backend always grabs, releasing it right after every edge hit");
    }
    let dwell = server.config.edge_return_dwell;
    if passive && !dwell.is_zero() {
        log::info!("edge_return_only: the pointer has to stay {dwell:?} on the edge before control is handed back");
    } else if edge_return && !dwell.is_zero() {
        log::warn!("edge_return_only: the dwell time needs passive edge barriers, handing back at once");
    }
    // a dwell cut short by a capture restart must not complete on its own later
    if server.edge_return.borrow_mut().cancel_dwell() {
        edge_fx::post(edge_fx::Event::DwellCancel);
    }

    // Tracks which capture handles currently have an edge barrier, so that
    // Create/Destroy requests are idempotent (InputCapture::create panics on a
    // duplicate handle and destroy expects an existing one). Reset on every
    // (re)start of capture, matching the fresh InputCapture instance.
    let mut created: HashSet<CaptureHandle> = HashSet::new();

    // Only create barriers for clients that are both active and connected;
    // the keepalive task adds the rest once their peers respond.
    let initial: Vec<(CaptureHandle, Position)> = {
        let client_manager = server.client_manager.borrow();
        client_manager
            .get_client_states()
            .filter(|(_, (_, s))| s.active && s.connected)
            .map(|(h, (c, _))| (h, to_capture_pos(c.pos)))
            .collect()
    };
    for (handle, pos) in initial {
        capture.create(handle, pos).await?;
        created.insert(handle);
    }

    loop {
        // when the pointer has been on the edge long enough (or has been off it too long)
        let dwell_wake = server.edge_return.borrow().dwell_wake();
        tokio::select! {
            event = capture.next() => match event {
                Some(event) => {
                    let event = event?;
                    let keep_going = if edge_return {
                        handle_edge_return_event(server, &mut capture, passive, sender_tx, event).await?
                    } else {
                        handle_capture_event(server, &mut capture, sender_tx, event).await?
                    };
                    if !keep_going {
                        break;
                    }
                }
                None => return Ok(()),
            },
            e = notify_rx.recv() => {
                log::debug!("input capture notify rx: {e:?}");
                match e {
                    Some(e) => match e {
                        CaptureRequest::Release => {
                            log::info!("CaptureRequest::Release → capture.release()");
                            capture.release().await?;
                            server.state.replace(State::Receiving);
                        }
                        CaptureRequest::Create(h, p) => {
                            // de-dup: only create if we don't already have it
                            if created.insert(h) {
                                capture.create(h, p).await?;
                            }
                        }
                        CaptureRequest::Destroy(h) => {
                            // de-dup: only destroy a barrier that actually exists
                            if created.remove(&h) {
                                capture.destroy(h).await?;
                            }
                        }
                    },
                    None => break,
                }
            }
            _ = sleep_until(dwell_wake) => {
                if !settle_dwell(server, sender_tx) {
                    break;
                }
            }
            _ = server.cancelled() => break,
        }
    }
    capture.terminate().await?;
    Ok(())
}

/// sleeps until `at`; never returns for `None`
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

async fn handle_capture_event(
    server: &Server,
    capture: &mut InputCapture,
    sender_tx: &Sender<(ProtoEvent, SocketAddr)>,
    event: (CaptureHandle, CaptureEvent),
) -> Result<bool, CaptureError> {
    let (handle, event) = event;
    log::trace!("({handle}) {event:?}");

    // only passive capture reports the pointer leaving a barrier
    if event == CaptureEvent::End {
        return Ok(true);
    }

    // capture started
    if event == CaptureEvent::Begin {
        // Safety net: never lock the pointer for a client that is not
        // currently connected. The barrier should already be absent for
        // offline clients, but this guards the race where the pointer reaches
        // the edge in the instant before the keepalive task tears it down.
        if !server.is_connected(handle) {
            log::info!("({handle}) capture begin but client not connected → releasing immediately");
            capture.release().await?;
            return Ok(true);
        }
        // wait for remote to acknowlegde enter
        server.set_state(State::AwaitAck);
        server.set_active(Some(handle));
        // restart ping timer to release capture if unreachable
        server.restart_ping_timer();
        // spawn enter hook cmd
        spawn_hook_command(server, handle);
    }

    // release capture if emulation set state to Receiveing: a peer sent `Enter`
    // because its (emulated) pointer reached its edge facing us, so put the
    // cursor back on the edge it left through
    if server.get_state() == State::Receiving {
        log::info!("state==Receiving on capture event {event:?} → capture.release_to_edge() (peer took control back)");
        capture.release_to_edge().await?;
        return Ok(true);
    }

    // check release bind
    if capture.keys_pressed(&server.release_bind) {
        log::info!("release_bind pressed → capture.release()");
        // release-bind 的 down 已经发给对端，松开时本机已切回透传、up 不会再转发。
        // 先补发所有仍按着的键的 key-up 和清空的修饰键，否则对端会一直以为它们按着
        // （上游 373e382 同类修复；Leave 走 UDP 可能丢，不能只靠对端的 release_keys）。
        let held = capture.take_pressed_keys();
        if let Some(addr) = server.active_addr(handle) {
            for key in held {
                let up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = sender_tx.send((up, addr)) {
                    log::warn!("failed to send key-up on release-bind: {e}");
                }
            }
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = sender_tx.send((mods_zero, addr)) {
                log::warn!("failed to reset modifiers on release-bind: {e}");
            }
        }
        capture.release().await?;
        server.set_state(State::Receiving);
    }

    if let Some(addr) = server.active_addr(handle) {
        let event = match server.get_state() {
            State::Sending => match event {
                CaptureEvent::Begin => ProtoEvent::Enter(0),
                CaptureEvent::Input(e) => ProtoEvent::Input(e),
                // returned early above
                CaptureEvent::End => return Ok(true),
            },
            /* send additional enter events until acknowleged */
            State::AwaitAck => ProtoEvent::Enter(0),
            /* released capture */
            State::Receiving => ProtoEvent::Leave(0),
        };
        if sender_tx.send((event, addr)).is_err() {
            // network task exited first (udp_send_rx dropped); release the
            // pointer if we just acquired it, then signal a clean loop exit
            // so the normal teardown path (capture.terminate()) still runs.
            log::warn!("sender channel closed → releasing capture and exiting capture loop");
            capture.release().await?;
            return Ok(false);
        }
    };

    Ok(true)
}

/// [`crate::config::Config::edge_return_only`]: nothing is captured or forwarded;
/// the pointer of the peer driving this device reaching the barrier facing that
/// peer sends it `Enter`, so it releases its capture and takes control back.
/// With a dwell time ([`crate::config::Config::edge_return_dwell`]) the pointer has
/// to stay on the barrier that long first, like the pointer has to on the peer's
/// screen edge before it crosses to us.
/// Returns `false` if the capture loop must exit.
async fn handle_edge_return_event(
    server: &Server,
    capture: &mut InputCapture,
    passive: bool,
    sender_tx: &Sender<(ProtoEvent, SocketAddr)>,
    (handle, event): (CaptureHandle, CaptureEvent),
) -> Result<bool, CaptureError> {
    // a dwell that is over but whose timer has not been polled yet (it and this event
    // can become ready together, in either order)
    if !settle_dwell(server, sender_tx) {
        return Ok(false);
    }
    match event {
        CaptureEvent::Begin => {}
        CaptureEvent::End => {
            server
                .edge_return
                .borrow_mut()
                .pointer_left(handle, Instant::now());
            return Ok(true);
        }
        CaptureEvent::Input(_) => return Ok(true),
    }
    if !passive {
        // the backend grabbed pointer and keyboard; give them back right away
        capture.release().await?;
    }

    let Some((edge, keys_held, addr)) = server
        .client_manager
        .borrow()
        .get(handle)
        .map(|(c, s)| (c.pos, s.has_pressed_keys, s.active_addr))
    else {
        return Ok(true);
    };
    let now = Instant::now();
    let dwell = server.config.edge_return_dwell;

    // without barrier "left" events there is no telling whether the pointer stays
    if dwell.is_zero() || !passive {
        let decision = server
            .edge_return
            .borrow_mut()
            .begin_hand_back(handle, edge, keys_held, now);
        match decision {
            Err(e) => log_refusal(handle, edge, e),
            Ok(()) => {
                let Some(addr) = addr else {
                    log::warn!("({handle}) {edge} edge reached but the peer has no address");
                    return Ok(true);
                };
                return Ok(hand_back(sender_tx, handle, edge, addr, None));
            }
        }
        return Ok(true);
    }

    let fx = edge_fx::seen_at();
    let started = server
        .edge_return
        .borrow_mut()
        .begin_dwell(handle, edge, keys_held, now, dwell, fx);
    match started {
        Err(e) => log_refusal(handle, edge, e),
        Ok(DwellStart::Started) => {
            log::info!("({handle}) pointer reached the {edge} edge → handing control back in {dwell:?} if it stays");
            if let Some((output, point)) = fx {
                edge_fx::post(edge_fx::Event::DwellStart {
                    edge: super::fx_edge(edge),
                    output,
                    point,
                });
            }
        }
        Ok(DwellStart::Resumed) => {
            log::debug!("({handle}) pointer is back on the {edge} edge, the dwell goes on")
        }
    }
    Ok(true)
}

fn log_refusal(handle: CaptureHandle, edge: lan_mouse_ipc::Position, why: Refusal) {
    match why {
        // the local mouse touched the edge: nothing to hand back
        Refusal::NotControlling => {
            log::debug!("({handle}) {edge} edge reached, not handing back: {why}")
        }
        _ => log::info!("({handle}) {edge} edge reached, not handing back: {why}"),
    }
}

/// Settles the dwell if its time has come: hands control back if the pointer stayed
/// on the edge, otherwise drops it. Returns `false` if the capture loop must exit.
fn settle_dwell(server: &Server, sender_tx: &Sender<(ProtoEvent, SocketAddr)>) -> bool {
    let end = server.edge_return.borrow_mut().dwell_due(
        |handle| {
            server
                .client_manager
                .borrow()
                .get(handle)
                .is_some_and(|(_, s)| s.has_pressed_keys)
        },
        Instant::now(),
    );
    let Some(DwellEnd {
        handle,
        edge,
        fx,
        result,
    }) = end
    else {
        return true;
    };
    match result {
        Ok(()) => {
            let addr = server
                .client_manager
                .borrow()
                .get(handle)
                .and_then(|(_, s)| s.active_addr);
            let Some(addr) = addr else {
                log::warn!("({handle}) dwell over on the {edge} edge but the peer has no address");
                return true;
            };
            hand_back(sender_tx, handle, edge, addr, fx)
        }
        Err(why) => {
            log_refusal(handle, edge, why);
            if fx.is_some() {
                edge_fx::post(edge_fx::Event::DwellCancel);
            }
            true
        }
    }
}

/// Tells `addr` to take control back (it is already booked as pending in
/// [`super::edge_return::EdgeReturn`]) and plays the crossing effect. `fx` is where the
/// dwell animation ran, if there was one. Returns `false` if the capture loop must exit.
fn hand_back(
    sender_tx: &Sender<(ProtoEvent, SocketAddr)>,
    handle: CaptureHandle,
    edge: lan_mouse_ipc::Position,
    addr: SocketAddr,
    fx: FxAt,
) -> bool {
    log::info!("({handle}) pointer reached the {edge} edge → Enter: handing control back to {addr}");
    if sender_tx.send((ProtoEvent::Enter(0), addr)).is_err() {
        log::warn!("sender channel closed → exiting capture loop");
        return false;
    }
    // 光标从这条边离开本机：液体沿边摊开。没播过 dwell 动画就直接摊开
    // （位置由 capture 后端经 edge_fx::seen 报告）
    let edge = super::fx_edge(edge);
    edge_fx::post(match fx {
        Some((output, point)) => edge_fx::Event::Crossed {
            edge,
            output,
            point,
        },
        None => edge_fx::Event::Spread { edge, at: None },
    });
    true
}

fn spawn_hook_command(server: &Server, handle: ClientHandle) {
    let Some(cmd) = server
        .client_manager
        .borrow()
        .get(handle)
        .and_then(|(c, _)| c.cmd.clone())
    else {
        return;
    };
    tokio::task::spawn_local(async move {
        log::info!("spawning command!");
        let mut child = match Command::new("sh").arg("-c").arg(cmd.as_str()).spawn() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("could not execute cmd: {e}");
                return;
            }
        };
        match child.wait().await {
            Ok(s) => {
                if s.success() {
                    log::info!("{cmd} exited successfully");
                } else {
                    log::warn!("{cmd} exited with {s}");
                }
            }
            Err(e) => log::warn!("{cmd}: {e}"),
        }
    });
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}
