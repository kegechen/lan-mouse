//! Wayland overlay: a wlr-layer-shell surface on the overlay layer, anchored to
//! the edge the effect plays on and spanning all of it, with an empty input
//! region (click-through) and no keyboard interactivity. It only exists while
//! something is visible.
//!
//! Coordinates are logical compositor coordinates (xdg-output); the buffer is
//! rendered at the output's integer scale.

use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_compositor::WlCompositor,
        wl_output::{self, WlOutput},
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::render::Frame;
use crate::scene::Place;
use crate::unix::{pipe_waker, poll_in, Pipe};
use crate::{Backend, Edge, Point, Rect, Waker};

/// how far the overlay reaches into the screen (dip); effects are clipped to it
const STRIP_DIP: i32 = 240;
const MAX_BUFFERS: usize = 3;

struct Output {
    /// registry name
    name: u32,
    wl: WlOutput,
    xdg: ZxdgOutputV1,
    scale: i32,
    pos: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

impl Output {
    fn logical(&self) -> Option<Rect> {
        let ((x, y), (w, h)) = (self.pos?, self.size?);
        Some(Rect { x, y, w, h })
    }
}

#[derive(Default)]
struct Surface {
    /// (width, height) of the last configure, logical px
    configured: Option<(u32, u32)>,
    closed: bool,
}

struct State {
    compositor: WlCompositor,
    shm: WlShm,
    layer_shell: ZwlrLayerShellV1,
    xdg_manager: ZxdgOutputManagerV1,
    outputs: Vec<Output>,
    surface: Surface,
}

impl State {
    fn add_output(&mut self, registry: &WlRegistry, name: u32, version: u32, qh: &QueueHandle<Self>) {
        let wl: WlOutput = registry.bind(name, version.min(4), qh, name);
        let xdg = self.xdg_manager.get_xdg_output(&wl, qh, name);
        self.outputs.push(Output {
            name,
            wl,
            xdg,
            scale: 1,
            pos: None,
            size: None,
        });
    }

    fn output(&mut self, name: u32) -> Option<&mut Output> {
        self.outputs.iter_mut().find(|o| o.name == name)
    }
}

/// shm buffer backed by a memfd mapped into this process
struct Buf {
    _fd: OwnedFd,
    map: *mut u32,
    len: usize,
    pool: WlShmPool,
    buffer: WlBuffer,
    busy: Arc<AtomicBool>,
    /// what is drawn into it (buffer px)
    drawn: Option<Area>,
}

impl Drop for Buf {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe { libc::munmap(self.map as *mut libc::c_void, self.len * 4) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Area {
    fn intersect(&self, o: &Area) -> Option<Area> {
        let (x0, y0) = (self.x.max(o.x), self.y.max(o.y));
        let (x1, y1) = ((self.x + self.w).min(o.x + o.w), (self.y + self.h).min(o.y + o.h));
        (x0 < x1 && y0 < y1).then_some(Area {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }

    fn union(&self, o: &Area) -> Area {
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let (x1, y1) = ((self.x + self.w).max(o.x + o.w), (self.y + self.h).max(o.y + o.h));
        Area {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        }
    }
}

struct Overlay {
    /// (output registry name, edge, scale)
    key: (u32, Edge, i32),
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    /// what the buffer covers, in scaled global coordinates (the effect's device px)
    area: Area,
    /// buffer size, px
    bw: i32,
    bh: i32,
    bufs: Vec<Buf>,
    /// region drawn into the buffer committed last (buffer px)
    last: Option<Area>,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.layer.destroy();
        self.surface.destroy();
        self.bufs.clear();
    }
}

/// wait before the first reconnect attempt after a failed one
const RECONNECT_MIN: Duration = Duration::from_millis(500);
/// the wait doubles with every failed attempt up to this
const RECONNECT_MAX: Duration = Duration::from_secs(8);

/// a connection to the compositor with the globals this backend needs
struct Link {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
}

pub(crate) struct Wayland {
    _conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    overlay: Option<Overlay>,
    pipe: Pipe,
    broken: bool,
    /// while broken: when the next reconnect may be tried, and how long the wait
    /// was that led to it (`None` before the first attempt)
    retry: Option<(Instant, Duration)>,
    last_frame: Instant,
}

#[derive(Debug)]
pub(crate) struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err(e: impl std::fmt::Display) -> Error {
    Error(e.to_string())
}

/// connects to the compositor and reads the outputs
fn connect() -> Result<Link, Error> {
    let conn = Connection::connect_to_env().map_err(err)?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(err)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ()).map_err(err)?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(err)?;
    let layer_shell: ZwlrLayerShellV1 = globals
        .bind(&qh, 1..=4, ())
        .map_err(|e| Error(format!("wlr-layer-shell: {e}")))?;
    let xdg_manager: ZxdgOutputManagerV1 = globals
        .bind(&qh, 1..=3, ())
        .map_err(|e| Error(format!("xdg-output: {e}")))?;
    let mut state = State {
        compositor,
        shm,
        layer_shell,
        xdg_manager,
        outputs: vec![],
        surface: Surface::default(),
    };
    let outputs: Vec<(u32, u32)> = globals.contents().with_list(|l| {
        l.iter()
            .filter(|g| g.interface == WlOutput::interface().name)
            .map(|g| (g.name, g.version))
            .collect()
    });
    for (name, version) in outputs {
        state.add_output(globals.registry(), name, version, &qh);
    }
    // outputs' scale and logical geometry
    queue.roundtrip(&mut state).map_err(err)?;
    queue.roundtrip(&mut state).map_err(err)?;
    log::info!(
        "edge fx: wayland overlay, outputs {:?}",
        state
            .outputs
            .iter()
            .map(|o| (o.logical(), o.scale))
            .collect::<Vec<_>>()
    );
    Ok(Link {
        conn,
        queue,
        qh,
        state,
    })
}

impl Wayland {
    pub(crate) fn new() -> Result<Self, Error> {
        let Link {
            conn,
            queue,
            qh,
            state,
        } = connect()?;
        Ok(Self {
            _conn: conn,
            queue,
            qh,
            state,
            overlay: None,
            pipe: Pipe::new().map_err(err)?,
            broken: false,
            retry: None,
            last_frame: Instant::now(),
        })
    }

    /// Reconnects after the compositor went away (a restart, a logout): without
    /// this the overlay would stay disabled for the rest of the process's life.
    /// Called when something is about to be shown, so an idle process never polls;
    /// failed attempts back off, a compositor that is still starting up is not hammered.
    fn reconnect(&mut self) {
        if !self.broken {
            return;
        }
        let now = Instant::now();
        if self.retry.is_some_and(|(at, _)| now < at) {
            return;
        }
        match connect() {
            Ok(link) => {
                log::info!("edge fx: reconnected to the wayland compositor");
                // the waker pipe stays: the effect thread handed its write end out
                self._conn = link.conn;
                self.queue = link.queue;
                self.qh = link.qh;
                self.state = link.state;
                self.overlay = None;
                self.broken = false;
                self.retry = None;
            }
            Err(e) => {
                let wait = self
                    .retry
                    .map_or(RECONNECT_MIN, |(_, w)| (w * 2).min(RECONNECT_MAX));
                log::debug!("edge fx: wayland reconnect failed ({e}), next try in {wait:?}");
                self.retry = Some((now + wait, wait));
            }
        }
    }

    fn output_for(&self, output: Rect, point: Point) -> Option<&Output> {
        let os = &self.state.outputs;
        os.iter()
            .find(|o| o.logical() == Some(output))
            .or_else(|| os.iter().find(|o| o.logical().is_some_and(|r| r.contains(point))))
            .or_else(|| os.iter().find(|o| o.logical().is_some()))
    }

    /// dispatch queued and readable events; waits up to `timeout` for input
    /// (`None` = forever). Returns whether the waker fired.
    fn pump(&mut self, timeout: Option<Duration>) -> bool {
        if self.broken {
            let woken = poll_in(&[self.pipe.rd.as_raw_fd()], timeout)[0];
            self.pipe.drain();
            return woken;
        }
        let _ = self.queue.flush();
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            return self.fail(&format!("dispatch: {e}"));
        }
        let Some(guard) = self.queue.prepare_read() else {
            let _ = self.queue.dispatch_pending(&mut self.state);
            return false;
        };
        let wl_fd = guard.connection_fd().as_raw_fd();
        let ready = poll_in(&[wl_fd, self.pipe.rd.as_raw_fd()], timeout);
        if ready[0] {
            match guard.read() {
                Ok(_) => {}
                // poll() said readable but the events were taken meanwhile
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return self.fail(&format!("read: {e}")),
            }
        } else {
            drop(guard);
        }
        if ready[1] {
            self.pipe.drain();
        }
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            return self.fail(&format!("dispatch: {e}"));
        }
        ready[1]
    }

    fn fail(&mut self, what: &str) -> bool {
        let proto = self._conn.protocol_error();
        log::warn!("edge fx: wayland connection lost ({what}; protocol error: {proto:?}), overlay disabled until it can reconnect");
        self.broken = true;
        self.retry = None;
        self.overlay = None;
        false
    }

    /// the layer surface for `key`, created and configured if needed
    fn overlay(&mut self, key: (u32, Edge, i32)) -> Option<&mut Overlay> {
        if self.overlay.as_ref().is_some_and(|o| o.key != key) || self.state.surface.closed {
            self.overlay = None;
        }
        if self.overlay.is_none() {
            self.overlay = self.create_overlay(key);
        }
        self.overlay.as_mut()
    }

    fn create_overlay(&mut self, key: (u32, Edge, i32)) -> Option<Overlay> {
        let (name, edge, scale) = key;
        let out = self.state.outputs.iter().find(|o| o.name == name)?;
        let logical = out.logical()?;
        let qh = &self.qh;
        let surface = self.state.compositor.create_surface(qh, ());
        let region: WlRegion = self.state.compositor.create_region(qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.set_buffer_scale(scale);
        let layer = self.state.layer_shell.get_layer_surface(
            &surface,
            Some(&out.wl),
            Layer::Overlay,
            "lan-mouse-edge-fx".into(),
            qh,
            (),
        );
        let depth = STRIP_DIP.min(match edge {
            Edge::Left | Edge::Right => logical.w,
            Edge::Top | Edge::Bottom => logical.h,
        }) as u32;
        // anchored to a corner with an explicit length instead of stretched along the
        // edge: compositors that animate edge-docked layer surfaces (treeland slides
        // panels in from their edge, waylib `getExclusiveZoneEdge`) leave corner-anchored
        // ones alone, and that slide-in would eat most of a sub-second effect
        let (lw, lh) = (logical.w.max(1) as u32, logical.h.max(1) as u32);
        let (anchor, w, h) = match edge {
            Edge::Left => (Anchor::Left | Anchor::Top, depth, lh),
            Edge::Right => (Anchor::Right | Anchor::Top, depth, lh),
            Edge::Top => (Anchor::Top | Anchor::Left, lw, depth),
            Edge::Bottom => (Anchor::Bottom | Anchor::Left, lw, depth),
        };
        layer.set_anchor(anchor);
        layer.set_size(w, h);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        self.state.surface = Surface::default();
        surface.commit();
        let t0 = Instant::now();
        while self.state.surface.configured.is_none() && !self.state.surface.closed {
            if self.queue.roundtrip(&mut self.state).is_err() || t0.elapsed() > Duration::from_secs(1) {
                log::warn!("edge fx: layer surface was not configured");
                layer.destroy();
                surface.destroy();
                return None;
            }
        }
        let (cw, ch) = self.state.surface.configured?;
        let (cw, ch) = (
            if cw == 0 { w } else { cw } as i32,
            if ch == 0 { h } else { ch } as i32,
        );
        // the buffer in scaled global coordinates
        let (ox, oy, ow, oh) = (logical.x, logical.y, logical.w, logical.h);
        let (lx, ly) = match edge {
            Edge::Left => (ox, oy),
            Edge::Right => (ox + ow - cw, oy),
            Edge::Top => (ox, oy),
            Edge::Bottom => (ox, oy + oh - ch),
        };
        log::debug!("edge fx: layer surface {cw}x{ch} @ ({lx},{ly}) scale {scale} for the {edge:?} edge");
        Some(Overlay {
            key,
            surface,
            layer,
            area: Area {
                x: lx * scale,
                y: ly * scale,
                w: cw * scale,
                h: ch * scale,
            },
            bw: cw * scale,
            bh: ch * scale,
            bufs: vec![],
            last: None,
        })
    }
}

fn new_buf(shm: &WlShm, qh: &QueueHandle<State>, w: i32, h: i32) -> Option<Buf> {
    let len = (w * h) as usize;
    let fd = unsafe { libc::memfd_create(b"lan-mouse-edge-fx\0".as_ptr() as *const _, libc::MFD_CLOEXEC) };
    if fd < 0 {
        log::warn!("edge fx: memfd_create: {}", io::Error::last_os_error());
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(fd.as_raw_fd(), (len * 4) as libc::off_t) } != 0 {
        log::warn!("edge fx: ftruncate: {}", io::Error::last_os_error());
        return None;
    }
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len * 4,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        log::warn!("edge fx: mmap: {}", io::Error::last_os_error());
        return None;
    }
    let busy = Arc::new(AtomicBool::new(false));
    let pool = shm.create_pool(fd.as_fd(), (len * 4) as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, qh, busy.clone());
    Some(Buf {
        _fd: fd,
        map: map as *mut u32,
        len,
        pool,
        buffer,
        busy,
        drawn: None,
    })
}

impl Backend for Wayland {
    fn revive(&mut self) {
        self.reconnect();
    }

    fn place(&mut self, edge: Edge, output: Rect, point: Point) -> Option<(Place, Point)> {
        let out = self.output_for(output, point)?;
        let r = out.logical()?;
        let s = out.scale.max(1);
        Some((
            Place {
                edge,
                output: Rect {
                    x: r.x * s,
                    y: r.y * s,
                    w: r.w * s,
                    h: r.h * s,
                },
                scale: s as f32,
            },
            (point.0 * s + s / 2, point.1 * s + s / 2),
        ))
    }

    fn device_point(&mut self, p: Point) -> Point {
        let s = self
            .state
            .outputs
            .iter()
            .find(|o| o.logical().is_some_and(|r| r.contains(p)))
            .map_or(1, |o| o.scale.max(1));
        (p.0 * s + s / 2, p.1 * s + s / 2)
    }

    fn locate_pointer(&mut self) -> Option<(Rect, Point)> {
        // a Wayland client only learns where the pointer is over its own surfaces
        None
    }

    fn primary_output(&mut self) -> Option<Rect> {
        self.state.outputs.iter().find_map(|o| o.logical())
    }

    fn present(&mut self, frame: Option<(&Place, &Frame)>) {
        if self.broken {
            return;
        }
        let Some((place, f)) = frame.filter(|(_, f)| f.w > 0 && f.h > 0) else {
            if self.overlay.take().is_some() {
                let _ = self.queue.flush();
            }
            return;
        };
        let s = place.scale.round().max(1.0) as i32;
        let logical = Rect {
            x: place.output.x / s,
            y: place.output.y / s,
            w: place.output.w / s,
            h: place.output.h / s,
        };
        let Some(name) = self.output_for(logical, (logical.x, logical.y)).map(|o| o.name) else {
            return;
        };
        let (shm, qh) = (self.state.shm.clone(), self.qh.clone());
        let Some(ov) = self.overlay((name, place.edge, s)) else {
            return;
        };
        let fa = Area {
            x: f.x,
            y: f.y,
            w: f.w as i32,
            h: f.h as i32,
        };
        // the part of the frame inside the strip, buffer px
        let local = fa.intersect(&ov.area).map(|a| Area {
            x: a.x - ov.area.x,
            y: a.y - ov.area.y,
            ..a
        });
        let free = ov.bufs.iter().position(|b| !b.busy.load(Ordering::Acquire));
        let idx = match free {
            Some(i) => i,
            None if ov.bufs.len() < MAX_BUFFERS => match new_buf(&shm, &qh, ov.bw, ov.bh) {
                Some(b) => {
                    ov.bufs.push(b);
                    ov.bufs.len() - 1
                }
                None => return,
            },
            // the compositor still holds all of them: drop this frame
            None => return,
        };
        let (bw, bh) = (ov.bw, ov.bh);
        let buf = &mut ov.bufs[idx];
        let px = unsafe { std::slice::from_raw_parts_mut(buf.map, buf.len) };
        if let Some(d) = buf.drawn.take() {
            for y in d.y..d.y + d.h {
                let row = (y * bw + d.x) as usize;
                px[row..row + d.w as usize].fill(0);
            }
        }
        if let Some(l) = local {
            for j in 0..l.h {
                let src = ((l.y + ov.area.y - f.y + j) as usize) * f.w + (l.x + ov.area.x - f.x) as usize;
                let dst = ((l.y + j) * bw + l.x) as usize;
                px[dst..dst + l.w as usize].copy_from_slice(&f.px[src..src + l.w as usize]);
            }
            buf.drawn = Some(l);
        }
        let damage = match (ov.last, local) {
            (Some(a), Some(b)) => Some(a.union(&b)),
            (a, b) => a.or(b),
        };
        let damage = damage.unwrap_or(Area {
            x: 0,
            y: 0,
            w: bw.min(1),
            h: bh.min(1),
        });
        buf.busy.store(true, Ordering::Release);
        ov.surface.attach(Some(&buf.buffer), 0, 0);
        ov.surface.damage_buffer(damage.x, damage.y, damage.w, damage.h);
        ov.surface.commit();
        ov.last = local;
        let _ = self.queue.flush();
    }

    fn wait(&mut self, animating: bool) {
        if animating {
            let frame = Duration::from_micros(16_667);
            loop {
                let el = self.last_frame.elapsed();
                if el >= frame {
                    break;
                }
                self.pump(Some(frame - el));
            }
            self.last_frame = Instant::now();
        } else {
            while !self.pump(None) {}
            self.last_frame = Instant::now();
        }
    }

    fn waker(&self) -> Waker {
        pipe_waker(self.pipe.wr)
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlOutput::interface().name => {
                state.add_output(registry, name, version, qh);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(i) = state.outputs.iter().position(|o| o.name == name) {
                    let o = state.outputs.remove(i);
                    o.xdg.destroy();
                    if o.wl.version() >= 3 {
                        o.wl.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event {
            if let Some(o) = state.output(*name) {
                o.scale = factor.max(1);
            }
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.output(*name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => o.pos = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => o.size = Some((width, height)),
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                state.surface.configured = Some((width, height));
            }
            zwlr_layer_surface_v1::Event::Closed => state.surface.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        busy: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            busy.store(false, Ordering::Release);
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: ZxdgOutputManagerV1);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlSurface);
