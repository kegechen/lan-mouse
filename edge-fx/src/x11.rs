//! X11 overlay: an override-redirect window with a 32-bit ARGB visual and an
//! empty input shape (click-through), covering the strip along the edge the
//! effect plays on. Needs a compositing manager for the alpha channel; without
//! one the backend is not used (the window would just be a black box).
//!
//! Talks the X11 protocol directly (x11rb), so it works from static binaries.
//! Coordinates are root window pixels.

use std::borrow::Cow;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::image::{BitsPerPixel, Image, ImageOrder, ScanlinePad};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _,
    CreateGCAux, CreateWindowAux, EventMask, PropMode, StackMode, VisualClass, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::render::Frame;
use crate::scene::Place;
use crate::unix::{pipe_waker, poll_in, Pipe};
use crate::{Backend, Edge, Point, Rect, Waker};

/// how far the overlay reaches into the screen (dip); effects are clipped to it
const STRIP_DIP: f32 = 240.0;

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

pub(crate) struct X11 {
    conn: RustConnection,
    root: xproto::Window,
    root_rect: Rect,
    win: xproto::Window,
    gc: xproto::Gcontext,
    scale: f32,
    /// window geometry while mapped
    area: Option<Rect>,
    /// region drawn last (window coordinates)
    drawn: Option<Rect>,
    monitors: Vec<Rect>,
    monitors_at: Option<Instant>,
    pipe: Pipe,
    bytes: Vec<u8>,
    last_frame: Instant,
    broken: bool,
}

fn intersect(a: &Rect, b: &Rect) -> Option<Rect> {
    let (x0, y0) = (a.x.max(b.x), a.y.max(b.y));
    let (x1, y1) = ((a.x + a.w).min(b.x + b.w), (a.y + a.h).min(b.y + b.h));
    (x0 < x1 && y0 < y1).then_some(Rect {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    })
}

impl X11 {
    pub(crate) fn new() -> Result<Self, Error> {
        let (conn, screen_num) = RustConnection::connect(None).map_err(err)?;
        let screen = conn.setup().roots[screen_num].clone();

        let cm = format!("_NET_WM_CM_S{screen_num}");
        let cm = conn.intern_atom(false, cm.as_bytes()).map_err(err)?.reply().map_err(err)?.atom;
        if conn.get_selection_owner(cm).map_err(err)?.reply().map_err(err)?.owner == x11rb::NONE {
            return Err(Error("no compositing manager running".into()));
        }
        if conn
            .extension_information(shape::X11_EXTENSION_NAME)
            .map_err(err)?
            .is_none()
        {
            return Err(Error("no SHAPE extension (needed for click-through)".into()));
        }
        let visual = screen
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.class == VisualClass::TRUE_COLOR)
            .map(|v| v.visual_id)
            .ok_or_else(|| Error("no 32-bit TrueColor visual".into()))?;

        let cmap = conn.generate_id().map_err(err)?;
        conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual)
            .map_err(err)?;
        let win = conn.generate_id().map_err(err)?;
        conn.create_window(
            32,
            win,
            screen.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .override_redirect(1)
                .colormap(cmap)
                .event_mask(EventMask::NO_EVENT),
        )
        .map_err(err)?;
        // empty input region: clicks go to whatever is below
        conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            win,
            0,
            0,
            &[],
        )
        .map_err(err)?;
        let atom = |name: &str| -> Result<u32, Error> {
            Ok(conn
                .intern_atom(false, name.as_bytes())
                .map_err(err)?
                .reply()
                .map_err(err)?
                .atom)
        };
        let (wm_type, dnd) = (atom("_NET_WM_WINDOW_TYPE")?, atom("_NET_WM_WINDOW_TYPE_DND")?);
        // a type compositors usually draw without shadow or animations
        conn.change_property32(PropMode::REPLACE, win, wm_type, AtomEnum::ATOM, &[dnd])
            .map_err(err)?;
        conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"lan-mouse-edge-fx",
        )
        .map_err(err)?;
        let gc = conn.generate_id().map_err(err)?;
        conn.create_gc(gc, win, &CreateGCAux::new()).map_err(err)?;
        conn.flush().map_err(err)?;

        // Xft.dpi is what toolkits scale by
        let scale = x11rb::resource_manager::new_from_resource_manager(&conn)
            .ok()
            .flatten()
            .and_then(|db| db.get_value::<f32>("Xft.dpi", "").ok().flatten())
            .map_or(1.0, |dpi| (dpi / 96.0).clamp(1.0, 4.0));
        log::info!("edge fx: x11 overlay, scale {scale}");

        Ok(Self {
            root: screen.root,
            root_rect: Rect {
                x: 0,
                y: 0,
                w: screen.width_in_pixels as i32,
                h: screen.height_in_pixels as i32,
            },
            conn,
            win,
            gc,
            scale,
            area: None,
            drawn: None,
            monitors: vec![],
            monitors_at: None,
            pipe: Pipe::new().map_err(err)?,
            bytes: vec![],
            last_frame: Instant::now(),
            broken: false,
        })
    }

    fn monitors(&mut self) -> &[Rect] {
        if self.monitors_at.map_or(true, |t| t.elapsed() > Duration::from_secs(5)) {
            self.monitors_at = Some(Instant::now());
            self.monitors = self
                .conn
                .randr_get_monitors(self.root, true)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| {
                    let mut m: Vec<_> = r.monitors.iter().map(|m| (m.primary, m)).collect();
                    // primary first
                    m.sort_by_key(|(p, _)| !*p);
                    m.into_iter()
                        .map(|(_, m)| Rect {
                            x: m.x as i32,
                            y: m.y as i32,
                            w: m.width as i32,
                            h: m.height as i32,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if self.monitors.is_empty() {
                self.monitors = vec![self.root_rect];
            }
        }
        &self.monitors
    }

    fn fail(&mut self, e: impl std::fmt::Display) {
        log::warn!("edge fx: x11 connection lost ({e}), overlay disabled");
        self.broken = true;
    }

    fn hide(&mut self) {
        if self.area.take().is_some() {
            let _ = self.conn.unmap_window(self.win);
            let _ = self.conn.flush();
        }
        self.drawn = None;
    }

    fn draw(&mut self, place: &Place, f: &Frame) -> Result<(), x11rb::errors::ConnectionError> {
        let o = place.output;
        let d = ((STRIP_DIP * place.scale).round() as i32).min(match place.edge {
            Edge::Left | Edge::Right => o.w,
            Edge::Top | Edge::Bottom => o.h,
        });
        let area = match place.edge {
            Edge::Left => Rect { w: d, ..o },
            Edge::Right => Rect { x: o.x + o.w - d, w: d, ..o },
            Edge::Top => Rect { h: d, ..o },
            Edge::Bottom => Rect { y: o.y + o.h - d, h: d, ..o },
        };
        if self.area != Some(area) {
            self.conn.configure_window(
                self.win,
                &ConfigureWindowAux::new()
                    .x(area.x)
                    .y(area.y)
                    .width(area.w as u32)
                    .height(area.h as u32)
                    .stack_mode(StackMode::ABOVE),
            )?;
            if self.area.is_none() {
                self.conn.map_window(self.win)?;
            }
            self.area = Some(area);
            // resizing / mapping exposes the window with its (transparent) background
            self.drawn = None;
        }
        if let Some(r) = self.drawn.take() {
            self.conn
                .clear_area(false, self.win, r.x as i16, r.y as i16, r.w as u16, r.h as u16)?;
        }
        let fr = Rect {
            x: f.x,
            y: f.y,
            w: f.w as i32,
            h: f.h as i32,
        };
        if let Some(r) = intersect(&fr, &area) {
            self.bytes.clear();
            for j in 0..r.h {
                let src = (r.y - f.y + j) as usize * f.w + (r.x - f.x) as usize;
                for p in &f.px[src..src + r.w as usize] {
                    self.bytes.extend_from_slice(&p.to_le_bytes());
                }
            }
            let img = Image::new(
                r.w as u16,
                r.h as u16,
                ScanlinePad::Pad32,
                32,
                BitsPerPixel::B32,
                ImageOrder::LsbFirst,
                Cow::Borrowed(&self.bytes),
            )
            .map_err(|_| x11rb::errors::ConnectionError::UnknownError)?;
            let local = Rect {
                x: r.x - area.x,
                y: r.y - area.y,
                ..r
            };
            img.put(&self.conn, self.win, self.gc, local.x as i16, local.y as i16)?;
            self.drawn = Some(local);
        }
        self.conn.flush()?;
        Ok(())
    }

    fn drain_events(&mut self) {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    self.fail(e);
                    break;
                }
            }
        }
    }
}

impl Backend for X11 {
    fn place(&mut self, edge: Edge, output: Rect, point: Point) -> Option<(Place, Point)> {
        Some((
            Place {
                edge,
                output,
                scale: self.scale,
            },
            point,
        ))
    }

    fn locate_pointer(&mut self) -> Option<(Rect, Point)> {
        if self.broken {
            return None;
        }
        let r = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        let p = (r.root_x as i32, r.root_y as i32);
        let root = self.root_rect;
        let m = self.monitors().iter().copied().find(|m| m.contains(p)).unwrap_or(root);
        Some((m, p))
    }

    fn primary_output(&mut self) -> Option<Rect> {
        self.monitors().first().copied()
    }

    fn present(&mut self, frame: Option<(&Place, &Frame)>) {
        if self.broken {
            return;
        }
        match frame.filter(|(_, f)| f.w > 0 && f.h > 0) {
            Some((place, f)) => {
                if let Err(e) = self.draw(place, f) {
                    self.fail(e);
                }
            }
            None => self.hide(),
        }
    }

    fn wait(&mut self, animating: bool) {
        let xfd = self.conn.stream().as_raw_fd();
        let rd = self.pipe.rd.as_raw_fd();
        if animating {
            let frame = Duration::from_micros(16_667);
            loop {
                let el = self.last_frame.elapsed();
                if el >= frame {
                    break;
                }
                poll_in(&[rd], Some(frame - el));
                self.pipe.drain();
            }
        } else {
            loop {
                let fds = if self.broken { vec![rd] } else { vec![rd, xfd] };
                let ready = poll_in(&fds, None);
                if !self.broken {
                    self.drain_events();
                }
                if ready[0] {
                    self.pipe.drain();
                    break;
                }
            }
        }
        self.last_frame = Instant::now();
    }

    fn waker(&self) -> Waker {
        pipe_waker(self.pipe.wr)
    }
}
