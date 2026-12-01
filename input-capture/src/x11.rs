//! Passive X11 edge detection using pure-Rust `x11rb` (no `libX11` needed).
//!
//! Subscribes to XInput2 `XI_RawMotion` on the root window and queries the
//! pointer position against RandR monitors. When the pointer reaches an outer
//! edge that has an active barrier, emits [`CaptureEvent::Begin`] (and reports
//! the position to `edge_fx::seen`); when it moves off, emits [`CaptureEvent::End`].
//! Never grabs the pointer or creates an input-blocking window, so panels/docks
//! along screen edges remain fully clickable.

use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::sync::mpsc as std_mpsc;
use std::task::{Context, Poll};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_core::Stream;
use tokio::sync::mpsc;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::{self, ConnectionExt as _, NotifyMask};
use x11rb::protocol::xinput::{self, ConnectionExt as _, Device, EventMask as XiEventMask, XIEventMask};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;

use super::{error::X11InputCaptureCreationError, Capture, CaptureError, CaptureEvent, Position};

/// Distance from a monitor's outer edge (pixels) still considered "touching" it.
/// Matches the Windows backend's 2px tolerance so tiny hand jitter during dwell
/// does not immediately drop the pointer off the barrier.
const BARRIER_TOL: i32 = 2;

enum Cmd {
    Create(Position),
    Destroy(Position),
    Terminate,
}

fn wake_pipe() -> io::Result<(WakeReceiver, WakeSender)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
    }
    Ok((WakeReceiver(fds[0]), WakeSender(fds[1])))
}

/// Thin wrapper so the worker thread owns the read end and the handle owns the write end.
struct WakeSender(RawFd);

impl WakeSender {
    fn wake(&self) {
        let b = [1u8];
        let _ = unsafe { libc::write(self.0, b.as_ptr().cast(), 1) };
    }
}

impl Drop for WakeSender {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

struct WakeReceiver(RawFd);

impl WakeReceiver {
    fn drain(&self) {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

impl Drop for WakeReceiver {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

pub struct X11InputCapture {
    cmd_tx: std_mpsc::Sender<Cmd>,
    wake: WakeSender,
    ev_rx: mpsc::UnboundedReceiver<Result<(Position, CaptureEvent), CaptureError>>,
    worker: Option<JoinHandle<()>>,
    passive: bool,
}

impl X11InputCapture {
    pub fn new() -> Result<Self, X11InputCaptureCreationError> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|e| X11InputCaptureCreationError::Connect(e.to_string()))?;
        let screen = conn.setup().roots[screen_num].clone();
        let root = screen.root;
        let root_rect = edge_fx::Rect {
            x: 0,
            y: 0,
            w: screen.width_in_pixels as i32,
            h: screen.height_in_pixels as i32,
        };

        // Verify XInput2 >= 2.0 is available
        if conn
            .extension_information(xinput::X11_EXTENSION_NAME)
            .map_err(|e| X11InputCaptureCreationError::Protocol(e.to_string()))?
            .is_none()
        {
            return Err(X11InputCaptureCreationError::NoXInput2);
        }
        let xi_ver = conn
            .xinput_xi_query_version(2, 0)
            .map_err(|e| X11InputCaptureCreationError::Protocol(e.to_string()))?
            .reply()
            .map_err(|e| X11InputCaptureCreationError::Protocol(e.to_string()))?;
        if xi_ver.major_version < 2 {
            return Err(X11InputCaptureCreationError::NoXInput2);
        }

        // Subscribe to XI_RawMotion on the root window for all master pointers
        // (covers both physical mice and uinput virtual pointers).
        conn.xinput_xi_select_events(
            root,
            &[XiEventMask {
                deviceid: u16::from(Device::ALL_MASTER),
                mask: vec![XIEventMask::RAW_MOTION],
            }],
        )
        .map_err(|e| X11InputCaptureCreationError::Protocol(e.to_string()))?;

        // Subscribe to RandR monitor layout changes if available.
        let has_randr = conn
            .extension_information(randr::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some();
        if has_randr {
            let _ = conn.randr_select_input(
                root,
                NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE,
            );
        }
        conn.flush()
            .map_err(|e| X11InputCaptureCreationError::Protocol(e.to_string()))?;

        let scale = x11rb::resource_manager::new_from_resource_manager(&conn)
            .ok()
            .flatten()
            .and_then(|db| db.get_value::<f32>("Xft.dpi", "").ok().flatten())
            .map_or(1.0, |dpi| (dpi / 96.0).clamp(1.0, 4.0));

        let (wake_rx, wake_tx) = wake_pipe()?;

        let (cmd_tx, cmd_rx) = std_mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();

        let worker = std::thread::Builder::new()
            .name("x11-input-capture".into())
            .spawn(move || {
                run_worker(conn, root, root_rect, has_randr, scale, wake_rx, cmd_rx, ev_tx);
            })?;

        log::info!("x11 input capture: XI2 raw motion ready (scale {scale})");

        Ok(Self {
            cmd_tx,
            wake: wake_tx,
            ev_rx,
            worker: Some(worker),
            passive: false,
        })
    }

    fn send_cmd(&self, cmd: Cmd) {
        let _ = self.cmd_tx.send(cmd);
        self.wake.wake();
    }
}

impl Drop for X11InputCapture {
    fn drop(&mut self) {
        self.send_cmd(Cmd::Terminate);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[async_trait]
impl Capture for X11InputCapture {
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        if !self.passive {
            log::warn!("x11 input capture only supports passive edge detection (edge_return_only)");
        }
        self.send_cmd(Cmd::Create(pos));
        Ok(())
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.send_cmd(Cmd::Destroy(pos));
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.send_cmd(Cmd::Terminate);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        Ok(())
    }

    fn set_passive(&mut self, passive: bool) -> bool {
        self.passive = passive;
        true
    }
}

impl Stream for X11InputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.ev_rx.poll_recv(cx)
    }
}

fn query_monitors(conn: &RustConnection, root: xproto::Window, root_rect: edge_fx::Rect) -> Vec<edge_fx::Rect> {
    let monitors: Vec<edge_fx::Rect> = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.monitors
                .into_iter()
                .map(|m| edge_fx::Rect {
                    x: m.x as i32,
                    y: m.y as i32,
                    w: m.width as i32,
                    h: m.height as i32,
                })
                .collect()
        })
        .unwrap_or_default();
    if monitors.is_empty() {
        vec![root_rect]
    } else {
        monitors
    }
}

fn is_outer_edge(
    monitor: edge_fx::Rect,
    point: (i32, i32),
    pos: Position,
    monitors: &[edge_fx::Rect],
) -> bool {
    let (x, y) = point;
    let probe = match pos {
        Position::Left => (monitor.x - 1, y),
        Position::Right => (monitor.x + monitor.w, y),
        Position::Top => (x, monitor.y - 1),
        Position::Bottom => (x, monitor.y + monitor.h),
    };
    !monitors.iter().any(|m| m.contains(probe))
}

fn in_trigger_span(
    point: (i32, i32),
    monitor: edge_fx::Rect,
    pos: Position,
    margin: i32,
) -> bool {
    let (coord, start, len) = match pos {
        Position::Left | Position::Right => (point.1, monitor.y, monitor.h),
        Position::Top | Position::Bottom => (point.0, monitor.x, monitor.w),
    };
    let m = margin.clamp(0, len / 4);
    coord >= start + m && coord < start + len - m
}

fn touching_edge(
    point: (i32, i32),
    monitors: &[edge_fx::Rect],
    active: &HashSet<Position>,
    margin: i32,
) -> Option<(Position, edge_fx::Rect)> {
    let monitor = monitors.iter().copied().find(|m| m.contains(point))?;
    let (x, y) = point;
    [
        Position::Left,
        Position::Right,
        Position::Top,
        Position::Bottom,
    ]
    .into_iter()
    .filter(|pos| active.contains(pos))
    .find(|&pos| {
        let touching = match pos {
            Position::Left => x - monitor.x <= BARRIER_TOL,
            Position::Right => (monitor.x + monitor.w - 1) - x <= BARRIER_TOL,
            Position::Top => y - monitor.y <= BARRIER_TOL,
            Position::Bottom => (monitor.y + monitor.h - 1) - y <= BARRIER_TOL,
        };
        touching
            && is_outer_edge(monitor, point, pos, monitors)
            && in_trigger_span(point, monitor, pos, margin)
    })
    .map(|pos| (pos, monitor))
}

fn run_worker(
    conn: RustConnection,
    root: xproto::Window,
    root_rect: edge_fx::Rect,
    has_randr: bool,
    scale: f32,
    wake_rx: WakeReceiver,
    cmd_rx: std_mpsc::Receiver<Cmd>,
    ev_tx: mpsc::UnboundedSender<Result<(Position, CaptureEvent), CaptureError>>,
) {
    let xfd = conn.stream().as_raw_fd();
    let wfd = wake_rx.0;
    let margin = (edge_fx::trigger_margin_dip() * scale).round() as i32;

    let mut monitors = if has_randr {
        query_monitors(&conn, root, root_rect)
    } else {
        vec![root_rect]
    };
    let mut monitors_at = Instant::now();
    let mut active: HashSet<Position> = HashSet::new();
    let mut on_edge: Option<Position> = None;

    loop {
        let mut fds = [
            libc::pollfd {
                fd: wfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = ev_tx.send(Err(CaptureError::Io(err)));
            break;
        }

        if fds[0].revents != 0 {
            wake_rx.drain();
            let mut stop = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    Cmd::Create(pos) => {
                        log::debug!("x11 input capture: create barrier {pos}");
                        active.insert(pos);
                    }
                    Cmd::Destroy(pos) => {
                        log::debug!("x11 input capture: destroy barrier {pos}");
                        active.remove(&pos);
                        if on_edge == Some(pos) {
                            on_edge = None;
                            edge_fx::unseen();
                        }
                    }
                    Cmd::Terminate => {
                        stop = true;
                        break;
                    }
                }
            }
            if stop {
                if on_edge.take().is_some() {
                    edge_fx::unseen();
                }
                break;
            }
        }

        if fds[1].revents != 0 {
            let mut saw_motion = false;
            let mut saw_randr = false;
            let mut broken = false;

            loop {
                match conn.poll_for_event() {
                    Ok(Some(XEvent::XinputRawMotion(_))) => saw_motion = true,
                    Ok(Some(XEvent::RandrScreenChangeNotify(_) | XEvent::RandrNotify(_))) => {
                        saw_randr = true;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        log::warn!("x11 input capture: connection lost ({e})");
                        let _ = ev_tx.send(Err(CaptureError::Io(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            e.to_string(),
                        ))));
                        broken = true;
                        break;
                    }
                }
            }
            if broken {
                if on_edge.take().is_some() {
                    edge_fx::unseen();
                }
                break;
            }

            if has_randr && (saw_randr || monitors_at.elapsed() > Duration::from_secs(5)) {
                monitors = query_monitors(&conn, root, root_rect);
                monitors_at = Instant::now();
            }

            if saw_motion && !active.is_empty() {
                let reply = match conn.query_pointer(root).and_then(|c| {
                    c.reply()
                        .map_err(|e| x11rb::errors::ConnectionError::from(io::Error::other(e.to_string())))
                }) {
                    Ok(r) => r,
                    Err(e) => {
                        log::warn!("x11 input capture: query_pointer failed ({e})");
                        let _ = ev_tx.send(Err(CaptureError::Io(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            e.to_string(),
                        ))));
                        if on_edge.take().is_some() {
                            edge_fx::unseen();
                        }
                        break;
                    }
                };
                let point = (reply.root_x as i32, reply.root_y as i32);
                match touching_edge(point, &monitors, &active, margin) {
                    Some((pos, monitor)) => {
                        edge_fx::seen(monitor, point);
                        if let Some(prev) = on_edge {
                            if prev != pos {
                                let _ = ev_tx.send(Ok((prev, CaptureEvent::End)));
                            }
                        }
                        on_edge = Some(pos);
                        // Always emit Begin on motion while on the edge: if the pointer
                        // was already sitting on the edge from a previous crossing and the
                        // user pushes into it again, EdgeReturn::begin_dwell starts (or
                        // idempotently resumes) the dwell timer.
                        let _ = ev_tx.send(Ok((pos, CaptureEvent::Begin)));
                    }
                    None => {
                        if let Some(prev) = on_edge.take() {
                            edge_fx::unseen();
                            let _ = ev_tx.send(Ok((prev, CaptureEvent::End)));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> edge_fx::Rect {
        edge_fx::Rect { x, y, w, h }
    }

    #[test]
    fn bottom_edge_triggers_within_tolerance_and_respects_margin() {
        let monitors = [r(0, 0, 3840, 2160)];
        let active = HashSet::from([Position::Bottom]);
        // Center of bottom edge, within BARRIER_TOL (2157..=2159)
        assert_eq!(
            touching_edge((1920, 2159), &monitors, &active, 144),
            Some((Position::Bottom, monitors[0]))
        );
        assert_eq!(
            touching_edge((1920, 2157), &monitors, &active, 144),
            Some((Position::Bottom, monitors[0]))
        );
        // 3px away -> not touching
        assert_eq!(touching_edge((1920, 2156), &monitors, &active, 144), None);
        // Too close to left/right corners -> excluded by margin
        assert_eq!(touching_edge((100, 2159), &monitors, &active, 144), None);
        assert_eq!(touching_edge((3800, 2159), &monitors, &active, 144), None);
        // Top edge not active -> None
        assert_eq!(touching_edge((1920, 0), &monitors, &active, 144), None);
    }

    #[test]
    fn internal_seam_between_monitors_is_not_outer_edge() {
        let monitors = [r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)];
        let active = HashSet::from([Position::Right, Position::Left, Position::Bottom]);
        // Seam at x=1919 (right of left monitor) is adjacent to right monitor
        assert_eq!(touching_edge((1919, 540), &monitors, &active, 96), None);
        // Seam at x=1920 (left of right monitor) is adjacent to left monitor
        assert_eq!(touching_edge((1920, 540), &monitors, &active, 96), None);
        // Outer right edge of right monitor works
        assert_eq!(
            touching_edge((3839, 540), &monitors, &active, 96),
            Some((Position::Right, monitors[1]))
        );
    }
}
