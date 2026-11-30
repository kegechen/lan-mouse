//! Liquid edge-crossing effect for lan-mouse.
//!
//! When the pointer is pushed against the edge of the screen it is about to leave
//! through, a gel-like meniscus rises to meet it, the pointer turns into a droplet
//! that is sucked into the edge (while the dwell timer runs) and the liquid spreads
//! out along the edge once it crossed. The screen that receives control lets a
//! droplet bud off the edge towards the pointer.
//!
//! The effect runs on its own thread with a click-through overlay window: a
//! layered window on Windows, an ARGB override-redirect window on X11 and a
//! layer-shell surface on Wayland. Callers just [`post`] events; everything is
//! best effort and silently does nothing where no overlay is available.
//!
//! Coordinates are the platform's global pointer coordinates (physical pixels on
//! Windows / X11, logical compositor coordinates on Wayland).

mod render;
mod scene;

#[cfg(windows)]
mod win32;
#[cfg(all(unix, not(target_os = "macos"), feature = "wayland"))]
mod wayland;
#[cfg(all(unix, not(target_os = "macos"), feature = "x11"))]
mod x11;
#[cfg(all(unix, not(target_os = "macos"), any(feature = "wayland", feature = "x11")))]
mod unix;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use render::{Frame, Renderer, AQUA};
use scene::{Params, Place, Scene, REACH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// output (monitor) rectangle
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, (x, y): Point) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

pub type Point = (i32, i32);

/// Half the length of the absorb animation along the edge (dip): its widest pool
/// (sigma 23) times the 3.2 sigma extent plus padding. Keeping crossings at least
/// this far from the ends of an edge keeps the animation fully on screen.
pub const TRIGGER_MARGIN_DIP: f32 = 96.0;

#[derive(Clone, Copy, Debug)]
pub enum Event {
    /// the pointer started dwelling on the edge it is about to cross
    DwellStart { edge: Edge, output: Rect, point: Point },
    /// it left the edge before the dwell time was over
    DwellCancel,
    /// the pointer left this screen through the edge
    Crossed { edge: Edge, output: Rect, point: Point },
    /// control arrived on this screen through `edge`; with `at: None` the backend
    /// looks up the pointer itself (only plays if the pointer is close to the edge)
    Emerge { edge: Edge, at: Option<(Rect, Point)> },
    /// control was handed back through `edge` without a dwell on this side
    Spread { edge: Edge, at: Option<(Rect, Point)> },
}

/// queue an effect event
pub fn post(event: Event) {
    if let Some(sh) = shared() {
        if !sh.demo {
            sh.post(event);
        }
    }
}

/// The local pointer moved (only while this screen has control). `near` is the
/// edge it is approaching — closer than [`attract_distance`] — if any.
pub fn pointer(near: Option<(Edge, Rect)>, point: Point) {
    if let Some(sh) = shared() {
        if !sh.demo {
            sh.pointer(near, point);
        }
    }
}

/// The pointer was seen at `point` on `output`; for platforms that cannot query
/// the pointer (Wayland), emerge / spread events without a position play there.
pub fn seen(output: Rect, point: Point) {
    if let Some(sh) = shared() {
        if !sh.dead.load(Ordering::Relaxed) {
            sh.inbox.lock().unwrap().seen = Some((output, point));
        }
    }
}

/// The pointer is no longer where [`seen`] last saw it.
pub fn unseen() {
    if let Some(sh) = shared() {
        sh.inbox.lock().unwrap().seen = None;
    }
}

/// Where [`seen`] last saw the pointer, if it is still there: lets a caller that
/// has no pointer position of its own (Wayland) post [`Event::DwellStart`] and
/// [`Event::Crossed`] for it.
pub fn seen_at() -> Option<(Rect, Point)> {
    let sh = shared()?;
    if sh.dead.load(Ordering::Relaxed) {
        return None;
    }
    let inbox = sh.inbox.lock().unwrap();
    inbox.seen
}

/// Dwell time set by the host (config) instead of `LAN_MOUSE_DWELL_MS`; `0` = unset.
static DWELL_OVERRIDE: AtomicU32 = AtomicU32::new(0);

/// Sets the dwell time the absorb animation runs for (it should match the time the
/// host really makes the pointer wait). Takes effect if called before the first event.
pub fn set_dwell_ms(ms: u32) {
    DWELL_OVERRIDE.store(ms, Ordering::Relaxed);
}

/// Starts the effect thread (and the demo, if enabled) right away instead of with
/// the first event, so the overlay is ready when it is needed.
pub fn init() {
    let _ = shared();
}

/// whether the effect is enabled (`LAN_MOUSE_EDGE_FX=0` turns it off)
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LAN_MOUSE_EDGE_FX").as_deref(),
            Ok("0" | "off" | "false" | "no")
        )
    })
}

/// device pixels per dip on `output` (monitor DPI on Windows, 1 elsewhere)
pub fn scale_for(output: Rect) -> f32 {
    #[cfg(windows)]
    {
        win32::monitor_scale(output)
    }
    #[cfg(not(windows))]
    {
        let _ = output;
        1.0
    }
}

/// Length kept free of triggering at both ends of an edge, dip: [`TRIGGER_MARGIN_DIP`]
/// unless `LAN_MOUSE_EDGE_MARGIN` sets another value (`0` = the whole edge triggers).
pub fn trigger_margin_dip() -> f32 {
    static M: OnceLock<f32> = OnceLock::new();
    *M.get_or_init(|| {
        std::env::var("LAN_MOUSE_EDGE_MARGIN")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|m| m.is_finite() && *m >= 0.0)
            .unwrap_or(TRIGGER_MARGIN_DIP)
    })
}

/// [`trigger_margin_dip`] in device pixels of `output`
pub fn trigger_margin(output: Rect) -> i32 {
    (trigger_margin_dip() * scale_for(output)).round() as i32
}

/// distance from the edge (device pixels) below which the meniscus rises
pub fn attract_distance(output: Rect) -> i32 {
    (Params::default().approach * scale_for(output)).ceil() as i32 + 1
}

type Waker = Box<dyn Fn() + Send + Sync>;

/// platform overlay
trait Backend {
    /// maps an output and a point on it to device coordinates, with the scale
    fn place(&mut self, edge: Edge, output: Rect, point: Point) -> Option<(Place, Point)>;
    /// a point in API coordinates (as passed to [`pointer`]) in device px
    fn device_point(&mut self, point: Point) -> Point {
        point
    }
    /// called before every round of work: a backend that lost its connection to the
    /// display server (a compositor restart) tries to get it back here
    fn revive(&mut self) {}
    /// where the pointer is, if the platform can tell
    fn locate_pointer(&mut self) -> Option<(Rect, Point)>;
    /// output the demo plays on
    fn primary_output(&mut self) -> Option<Rect>;
    /// show `frame` (drawn for `Place`), or hide the overlay
    fn present(&mut self, frame: Option<(&Place, &Frame)>);
    /// animating: wait for the next frame; otherwise block until woken
    fn wait(&mut self, animating: bool);
    fn waker(&self) -> Waker;
}

fn create_backend() -> Option<Box<dyn Backend>> {
    #[cfg(windows)]
    {
        win32::Win32::new().map(|b| Box::new(b) as Box<dyn Backend>)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    #[allow(unreachable_code)]
    {
        #[cfg(feature = "wayland")]
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            match wayland::Wayland::new() {
                Ok(b) => return Some(Box::new(b)),
                Err(e) => log::info!("edge fx: no wayland overlay ({e})"),
            }
        }
        #[cfg(feature = "x11")]
        if std::env::var_os("DISPLAY").is_some() {
            match x11::X11::new() {
                Ok(b) => return Some(Box::new(b)),
                Err(e) => log::info!("edge fx: no x11 overlay ({e})"),
            }
        }
        None
    }
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    {
        None
    }
}

#[derive(Default)]
struct Inbox {
    /// with what [`seen`] said when it was posted: by the time the effect thread
    /// gets to it the pointer may have moved on (and [`unseen`] cleared it)
    events: Vec<(Event, Option<(Rect, Point)>)>,
    cursor: Option<Point>,
    near: Option<(Edge, Rect)>,
    /// last position reported by [`seen`]
    seen: Option<(Rect, Point)>,
    dirty: bool,
}

struct Shared {
    inbox: Mutex<Inbox>,
    /// the effect thread is blocked waiting for input
    idle: AtomicBool,
    /// no backend: drop everything
    dead: AtomicBool,
    waker: OnceLock<Waker>,
    demo: bool,
}

impl Shared {
    fn wake(&self) {
        if self.idle.swap(false, Ordering::SeqCst) {
            if let Some(w) = self.waker.get() {
                w();
            }
        }
    }

    fn post(&self, event: Event) {
        if self.dead.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut ib = self.inbox.lock().unwrap();
            if ib.events.len() < 64 {
                let seen = ib.seen;
                ib.events.push((event, seen));
            }
            ib.dirty = true;
        }
        self.wake();
    }

    fn pointer(&self, near: Option<(Edge, Rect)>, point: Point) {
        if self.dead.load(Ordering::Relaxed) {
            return;
        }
        let wake = {
            let mut ib = self.inbox.lock().unwrap();
            let wake = near.is_some() || ib.near != near;
            ib.cursor = Some(point);
            ib.near = near;
            ib.dirty |= wake;
            wake
        };
        if wake {
            self.wake();
        }
    }
}

fn demo_mode() -> bool {
    matches!(
        std::env::var("LAN_MOUSE_INDICATOR_DEMO").as_deref(),
        Ok("1" | "true" | "TRUE")
    )
}

fn params() -> Params {
    let dwell = match DWELL_OVERRIDE.load(Ordering::Relaxed) {
        0 => std::env::var("LAN_MOUSE_DWELL_MS")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .filter(|&d| d > 0.0)
            .unwrap_or(300.0),
        ms => ms as f32,
    };
    Params {
        dwell,
        ..Default::default()
    }
}

fn shared() -> Option<&'static Shared> {
    static SHARED: OnceLock<Option<&'static Shared>> = OnceLock::new();
    *SHARED.get_or_init(|| {
        if !enabled() {
            return None;
        }
        let demo = demo_mode();
        let sh: &'static Shared = Box::leak(Box::new(Shared {
            inbox: Mutex::default(),
            idle: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            waker: OnceLock::new(),
            demo,
        }));
        let (primary_tx, primary_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("edge-fx".into())
            .spawn(move || {
                let Some(mut be) = create_backend() else {
                    log::info!("edge fx: no overlay backend, effect disabled");
                    sh.dead.store(true, Ordering::SeqCst);
                    sh.inbox.lock().unwrap().events.clear();
                    return;
                };
                let _ = sh.waker.set(be.waker());
                let _ = primary_tx.send(be.primary_output());
                drive(sh, be);
            });
        if spawned.is_err() {
            return None;
        }
        if demo {
            let _ = std::thread::Builder::new()
                .name("edge-fx-demo".into())
                .spawn(move || {
                    if let Ok(Some(out)) = primary_rx.recv() {
                        log::info!("edge fx demo on the right edge of {out:?}");
                        loop {
                            demo_loop(sh, out);
                        }
                    }
                });
        }
        Some(sh)
    })
}

/// the effect thread
fn drive(sh: &'static Shared, mut be: Box<dyn Backend>) {
    let t0 = Instant::now();
    let mut scene = Scene::new(params());
    let mut renderer = Renderer::default();
    let mut frame = Frame::default();
    loop {
        be.revive();
        let (events, cursor, near) = {
            let mut ib = sh.inbox.lock().unwrap();
            ib.dirty = false;
            (std::mem::take(&mut ib.events), ib.cursor.take(), ib.near)
        };
        let now = t0.elapsed().as_secs_f64() * 1000.0;

        if let Some(c) = cursor {
            match near.and_then(|(edge, out)| be.place(edge, out, c)) {
                Some((pl, c)) => scene.pointer(Some(pl), c),
                None => {
                    let c = be.device_point(c);
                    scene.pointer(None, c)
                }
            }
        } else if scene.wants_pointer() {
            // nobody feeds the pointer (this screen only receives input): follow it
            // here while a droplet is tethered to it
            if let Some((out, p)) = be.locate_pointer() {
                if let Some((_, p)) = scene.place().and_then(|pl| be.place(pl.edge, out, p)) {
                    scene.pointer(None, p);
                }
            }
        }

        for (ev, seen) in events {
            apply(&mut scene, be.as_mut(), ev, now, seen);
        }

        let shapes = scene.shapes(now);
        let place = scene.place();
        let visible = match &place {
            Some(place) => renderer.render(place, &shapes, &AQUA, &mut frame),
            None => false,
        };
        be.present(place.as_ref().filter(|_| visible).map(|p| (p, &frame)));

        if scene.animating() {
            be.wait(true);
        } else {
            sh.idle.store(true, Ordering::SeqCst);
            if sh.inbox.lock().unwrap().dirty {
                sh.idle.store(false, Ordering::SeqCst);
                continue;
            }
            be.wait(false);
            sh.idle.store(false, Ordering::SeqCst);
        }
    }
}

fn apply(
    scene: &mut Scene,
    be: &mut dyn Backend,
    ev: Event,
    now: f64,
    seen: Option<(Rect, Point)>,
) {
    log::debug!("edge fx: {ev:?}");
    match ev {
        Event::DwellStart { edge, output, point } => {
            if let Some((pl, p)) = be.place(edge, output, point) {
                scene.dwell_start(pl, p, now);
            }
        }
        Event::DwellCancel => scene.dwell_cancel(now),
        Event::Crossed { edge, output, point } => {
            if let Some((pl, p)) = be.place(edge, output, point) {
                scene.crossed(pl, p, now);
            }
        }
        Event::Emerge { edge, at } | Event::Spread { edge, at } => {
            let exact = at.is_some();
            let located = at.or_else(|| be.locate_pointer());
            // the droplet can follow the pointer if the backend can find it
            let tracked = located.is_some();
            let Some((output, point)) = located.or(seen) else {
                log::debug!("edge fx: pointer position unknown, skipping {ev:?}");
                return;
            };
            let Some((pl, p)) = be.place(edge, output, point) else {
                return;
            };
            // a guessed position far from the edge: the effect would look disconnected
            if !exact && pl.u(p) / pl.scale > REACH {
                log::debug!("edge fx: pointer too far from the {edge:?} edge, skipping");
                return;
            }
            match ev {
                Event::Emerge { .. } => scene.emerge(pl, p, now, tracked),
                _ => scene.spread(pl, p, now),
            }
        }
    }
}

/// `LAN_MOUSE_INDICATOR_DEMO=1`: replays the prototype's script on the right edge of
/// the primary output with a simulated pointer, forever (for screenshots)
fn demo_loop(sh: &Shared, out: Rect) {
    let edge = Edge::Right;
    let near = |x: i32| {
        (out.x + out.w - x <= attract_distance(out)).then_some((edge, out))
    };
    let dwell = params().dwell as u64;
    let cy = out.y + out.h / 2;
    let right = out.x + out.w - 1;
    let step = Duration::from_millis(8);
    let glide = |from: Point, to: Point, ms: u64| {
        let n = (ms / 8).max(1);
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let p = (
                from.0 + ((to.0 - from.0) as f32 * t) as i32,
                from.1 + ((to.1 - from.1) as f32 * t) as i32,
            );
            sh.pointer(near(p.0), p);
            std::thread::sleep(step);
        }
    };

    // approach and push against the edge
    glide((right - 470, cy - 50), (right, cy), 1100);
    sh.post(Event::DwellStart { edge, output: out, point: (right, cy) });
    glide((right, cy), (right, cy + 6), dwell);
    sh.post(Event::Crossed { edge, output: out, point: (right, cy + 6) });
    // "on the other screen"
    std::thread::sleep(Duration::from_millis(2000));
    // control comes back: the droplet buds off towards the pointer
    let back = (right - 8, cy + 30);
    sh.post(Event::Emerge { edge, at: Some((out, back)) });
    sh.pointer(near(back.0), back);
    glide(back, (back.0 - 200, back.1 + 20), 600);
    std::thread::sleep(Duration::from_millis(900));
    // touch the edge again, pull back before the dwell is over
    glide((back.0 - 200, back.1 + 20), (right, cy - 20), 420);
    sh.post(Event::DwellStart { edge, output: out, point: (right, cy - 20) });
    std::thread::sleep(Duration::from_millis(dwell / 2));
    sh.post(Event::DwellCancel);
    glide((right - 3, cy - 20), (right - 140, cy - 20), 300);
    std::thread::sleep(Duration::from_millis(1200));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(edge: Edge) -> Place {
        Place {
            edge,
            output: Rect { x: 0, y: 0, w: 600, h: 380 },
            scale: 2.0,
        }
    }

    /// renders the prototype's key moments and writes BMPs into `$EDGE_FX_DUMP`
    /// (`cargo test -p edge-fx dump_frames -- --ignored`)
    #[test]
    #[ignore]
    fn dump_frames() {
        let dir = std::env::var("EDGE_FX_DUMP").expect("EDGE_FX_DUMP");
        // the device output is 2x the prototype's 600x380 css px pane
        let out = Rect { x: 0, y: 0, w: 1200, h: 760 };
        let win = Place { output: out, ..place(Edge::Right) };
        let lin = Place { output: out, ..place(Edge::Left) };
        let times = [700.0, 1000.0, 1100.0, 1300.0, 1420.0, 1520.0, 1620.0, 1900.0];
        for &t in &times {
            let mut a = Scene::new(Params::default());
            let mut b = Scene::new(Params::default());
            // prototype script: the pointer reaches the right edge at ~1044 ms
            let ty = |t: f64| (240.0 + 90.0 * t.min(1044.0) / 1000.0) as i32;
            let x_at = |t: f64| (300.0 + 860.0 * t / 1000.0).min(1199.0) as i32;
            let mut now = 0.0;
            while now <= t {
                if now < 1044.0 {
                    let x = x_at(now);
                    let n = (1200 - x <= 113).then_some(win);
                    a.pointer(n, (x, ty(now)));
                } else if now < 1344.0 {
                    if a.place().is_none() || !a.animating() {
                        a.dwell_start(win, (1199, ty(now)), now);
                    }
                    a.pointer(Some(win), (1199, ty(now)));
                } else if !matches!(b.place(), Some(_)) {
                    a.crossed(win, (1199, ty(now)), now);
                    b.emerge(lin, (4, ty(now)), now, true);
                } else {
                    let dx = ((now - 1344.0) * 0.6) as i32;
                    b.pointer(None, (4 + dx, ty(now) - dx / 5));
                }
                now += 1000.0 / 60.0;
            }
            for (name, sc, pl) in [("win", &mut a, win), ("lin", &mut b, lin)] {
                let mut r = Renderer::default();
                let mut f = Frame::default();
                let shapes = sc.shapes(t);
                let vis = sc.place().is_some() && r.render(&pl, &shapes, &AQUA, &mut f);
                write_bmp(&format!("{dir}/{name}-{t}.bmp"), out, vis.then_some(&f), name == "lin");
            }
        }
    }

    /// composites the frame over a wallpaper-ish background, 24-bit BMP
    fn write_bmp(path: &str, out: Rect, f: Option<&Frame>, light: bool) {
        let (w, h) = (out.w as usize, out.h as usize);
        let mut img = vec![[0f32; 3]; w * h];
        for y in 0..h {
            for x in 0..w {
                let t = y as f32 / h as f32;
                img[y * w + x] = if light {
                    [0.84 - 0.18 * t, 0.9 - 0.13 * t, 0.92 - 0.12 * t]
                } else {
                    let g = (-(((x as f32 - 620.0).powi(2) + (y as f32 - 440.0).powi(2)) / 2.0e5)).exp();
                    [0.04 + 0.1 * g, 0.1 + 0.3 * g, 0.25 + 0.7 * g]
                };
            }
        }
        if let Some(f) = f {
            for j in 0..f.h {
                for i in 0..f.w {
                    let p = f.px[j * f.w + i];
                    let a = (p >> 24) as f32 / 255.0;
                    let src = [
                        ((p >> 16) & 255) as f32 / 255.0,
                        ((p >> 8) & 255) as f32 / 255.0,
                        (p & 255) as f32 / 255.0,
                    ];
                    let d = &mut img[(f.y as usize + j) * w + f.x as usize + i];
                    for c in 0..3 {
                        d[c] = src[c] + d[c] * (1.0 - a);
                    }
                }
            }
        }
        let row = (w * 3 + 3) & !3;
        let mut buf = Vec::with_capacity(54 + row * h);
        let size = (54 + row * h) as u32;
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&[0; 4]);
        buf.extend_from_slice(&54u32.to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&(w as i32).to_le_bytes());
        buf.extend_from_slice(&(h as i32).to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&24u16.to_le_bytes());
        buf.extend_from_slice(&[0; 24]);
        for y in (0..h).rev() {
            let start = buf.len();
            for x in 0..w {
                let p = img[y * w + x];
                for c in [2, 1, 0] {
                    buf.push((p[c].clamp(0.0, 1.0) * 255.0) as u8);
                }
            }
            buf.resize(start + row, 0);
        }
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn absorb_then_spread_then_nothing() {
        let pl = place(Edge::Right);
        let mut s = Scene::new(Params::default());
        s.dwell_start(pl, (599, 100), 0.0);
        assert_eq!(s.shapes(100.0).len(), 1);
        s.crossed(pl, (599, 100), 300.0);
        assert_eq!(s.shapes(500.0).len(), 1);
        assert!(s.animating());
        assert!(s.shapes(1200.0).is_empty());
        assert!(!s.animating());
    }

    #[test]
    fn handed_back_without_dwell_gulps_then_spreads() {
        let pl = place(Edge::Left);
        let mut s = Scene::new(Params::default());
        s.spread(pl, (0, 100), 0.0);
        let start = s.shapes(0.0);
        assert_eq!(start.len(), 1);
        let d = start[0].drop.expect("the gulp starts with a droplet");
        assert!(d.u > 0.0 && (d.a - d.b).abs() < 2.0, "round, on screen: {d:?}");
        let d = s.shapes(60.0)[0].drop.expect("still being gulped");
        assert!(d.u > 0.0 && d.b > d.a, "squashed against the edge: {d:?}");
        assert!(!s.shapes(400.0).is_empty());
        assert!(s.shapes(1100.0).is_empty());
        assert!(!s.animating());
    }

    #[test]
    fn renders_inside_the_output_only() {
        let pl = place(Edge::Top);
        let mut s = Scene::new(Params::default());
        s.dwell_start(pl, (5, 0), 0.0);
        let shapes = s.shapes(150.0);
        let mut f = Frame::default();
        assert!(Renderer::default().render(&pl, &shapes, &AQUA, &mut f));
        assert_eq!((f.x, f.y), (0, 0));
        assert!(f.x + f.w as i32 <= 600 && f.y + f.h as i32 <= 380);
        assert!(f.px.iter().any(|p| p >> 24 > 200), "the droplet is opaque");
    }
}
