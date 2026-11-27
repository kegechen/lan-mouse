//! Effect state machine: turns crossing events into liquid shapes over time.
//!
//! Straight port of the HTML prototype (`.omc/edge-fx/index.html`): the same
//! phases, easing curves and constants, only generalised to all four edges.
//! Lengths of shapes are in dip (device independent pixels), positions along
//! the edge in device pixels.

use crate::{Edge, Point, Rect};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Params {
    /// dwell time before the pointer crosses (ms); the absorb phase lasts this long
    pub dwell: f32,
    /// spread-out after crossing (ms)
    pub spread: f32,
    /// smooth-min bridge width between pool and droplet (dip): how sticky the liquid looks
    pub goo: f32,
    /// droplet radius (dip)
    pub drop: f32,
    /// emerge on the screen that gets control (ms)
    pub emerge: f32,
    /// distance from the edge at which the meniscus starts rising (dip)
    pub approach: f32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            dwell: 300.0,
            spread: 800.0,
            goo: 14.0,
            drop: 10.0,
            emerge: 480.0,
            approach: 56.0,
        }
    }
}

const CANCEL_MS: f32 = 240.0;
/// a droplet tethered to the pointer never gets further from the edge than this (dip)
const TETHER_MAX: f32 = 200.0;
/// emerge / spread requested without an exact position only play if the pointer is
/// at most this far from the edge (dip)
pub(crate) const REACH: f32 = 160.0;
/// where an emerging droplet heads when the pointer cannot be followed (dip)
const DRIFT_U: f32 = 30.0;
/// quick absorb played before the spread when control left without a dwell (ms)
const GULP_MS: f32 = 180.0;
/// absorb progress the gulp starts at: the droplet already grown, still round
const GULP_P0: f32 = 0.25;

/// one liquid blob: a Gaussian pool on the edge plus an optional droplet, blended
/// into one surface with a smooth minimum
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shape {
    /// center along the edge, device px
    pub c: f32,
    /// pool height (dip)
    pub h: f32,
    /// pool width (dip)
    pub sig: f32,
    pub drop: Option<Drop>,
    /// smooth-min bridge width (dip)
    pub k: f32,
    /// opacity
    pub op: f32,
}

/// ellipse; `u` along the inward edge normal, `v` along the edge, both relative
/// to the edge / the shape center (dip)
#[derive(Clone, Copy, Debug)]
pub(crate) struct Drop {
    pub u: f32,
    pub v: f32,
    pub a: f32,
    pub b: f32,
}

/// where effects are drawn: one edge of one output
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Place {
    pub edge: Edge,
    /// device px
    pub output: Rect,
    /// device px per dip
    pub scale: f32,
}

impl Place {
    /// distance of a pointer position from the edge in device px;
    /// the outermost pixel row / column counts as 1
    pub fn u(&self, p: Point) -> f32 {
        let o = &self.output;
        (match self.edge {
            Edge::Left => p.0 - o.x + 1,
            Edge::Right => o.x + o.w - p.0,
            Edge::Top => p.1 - o.y + 1,
            Edge::Bottom => o.y + o.h - p.1,
        }) as f32
    }

    /// position of a pointer along the edge (pixel center), device px
    pub fn along(&self, p: Point) -> f32 {
        match self.edge {
            Edge::Left | Edge::Right => p.1 as f32 + 0.5,
            Edge::Top | Edge::Bottom => p.0 as f32 + 0.5,
        }
    }

    /// extent of the edge, device px
    pub fn along_range(&self) -> (f32, f32) {
        let o = &self.output;
        match self.edge {
            Edge::Left | Edge::Right => (o.y as f32, (o.y + o.h) as f32),
            Edge::Top | Edge::Bottom => (o.x as f32, (o.x + o.w) as f32),
        }
    }
}

// ---- easing ----
fn clamp(x: f32, a: f32, b: f32) -> f32 {
    x.max(a).min(b)
}
pub(crate) fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
pub(crate) fn sstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
fn e_out_c(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}
fn e_in_c(t: f32) -> f32 {
    t * t * t
}
fn e_in_out_c(t: f32) -> f32 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}
fn e_out_back(t: f32) -> f32 {
    let c1 = 1.70158;
    let c3 = c1 + 1.0;
    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
}

/// the droplet being sucked into the edge while the dwell timer runs (`p` = 0..1)
struct Absorb {
    h: f32,
    sig: f32,
    a: f32,
    b: f32,
    u: f32,
}

fn absorb_state(p: f32, prm: &Params) -> Absorb {
    let r0 = prm.drop;
    let grow = 0.6 + 0.4 * e_out_c((p / 0.18).min(1.0));
    let e = e_in_out_c(p);
    let a = r0 * grow * (1.0 - 0.45 * e);
    let b = r0 * grow * (1.0 + 0.5 * e);
    Absorb {
        h: 10.0 + 7.0 * e,
        sig: 16.0 + 7.0 * e,
        a,
        b,
        u: a * (1.0 - 1.5 * e),
    }
}

/// spread starting from a fully absorbed droplet, after `gulp` ms of absorbing it
fn absorbed(prm: &Params, gulp: f32) -> Kind {
    let st = absorb_state(1.0, prm);
    Kind::Spread {
        h1: st.h,
        sig1: st.sig,
        drop: Some(Drop {
            u: st.u,
            v: 0.0,
            a: st.a,
            b: st.b,
        }),
        gulp,
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    /// liquid spreading out along the edge and fading after the pointer left through it;
    /// `gulp` ms of a quick absorb come first when there was no dwell to show one
    Spread {
        h1: f32,
        sig1: f32,
        drop: Option<Drop>,
        gulp: f32,
    },
    /// liquid gathering and a droplet budding off towards the pointer
    Emerge,
    /// dwell cancelled: the droplet snaps back
    Cancel { h: f32, sig: f32, r: f32 },
}

#[derive(Clone, Copy, Debug)]
struct Fx {
    kind: Kind,
    t0: f64,
    /// center along the edge, device px
    c: f32,
    /// tether target (pointer) relative to the edge / `c`, dip
    tu: f32,
    tv: f32,
}

#[derive(Default)]
pub(crate) struct Scene {
    pub prm: Params,
    place: Option<Place>,
    fx: Vec<Fx>,
    /// dwell start
    absorb: Option<f64>,
    /// the pointer is close to the edge of `place` (attract)
    near: bool,
    /// local pointer position; None while a peer is being controlled
    cursor: Option<Point>,
}

impl Scene {
    pub fn new(prm: Params) -> Self {
        Self {
            prm,
            ..Default::default()
        }
    }

    pub fn place(&self) -> Option<Place> {
        self.place
    }

    fn switch(&mut self, place: Place) {
        if self.place != Some(place) {
            self.fx.clear();
            self.absorb = None;
            self.place = Some(place);
        }
    }

    pub fn animating(&self) -> bool {
        self.absorb.is_some() || !self.fx.is_empty()
    }

    /// the local pointer moved; `near` is the edge it is approaching, if any
    pub fn pointer(&mut self, near: Option<Place>, cursor: Point) {
        self.cursor = Some(cursor);
        match near {
            Some(n) => {
                if self.place != Some(n) && !self.animating() {
                    self.place = Some(n);
                }
                self.near = self.place == Some(n);
            }
            None => self.near = false,
        }
    }

    pub fn dwell_start(&mut self, place: Place, point: Point, now: f64) {
        self.switch(place);
        self.absorb = Some(now);
        self.cursor = Some(point);
    }

    pub fn dwell_cancel(&mut self, now: f64) {
        let (Some(t0), Some(place)) = (self.absorb.take(), self.place) else {
            return;
        };
        let st = absorb_state(self.progress(t0, now), &self.prm);
        let cursor = self.cursor;
        let c = cursor.map_or((place.along_range().0 + place.along_range().1) / 2.0, |p| {
            place.along(p)
        });
        let tu = cursor.map_or(st.u, |p| place.u(p) / place.scale);
        self.fx.push(Fx {
            kind: Kind::Cancel {
                h: st.h,
                sig: st.sig,
                r: st.a.max(st.b),
            },
            t0: now,
            c,
            tu,
            tv: 0.0,
        });
    }

    /// the pointer left this screen through the edge
    pub fn crossed(&mut self, place: Place, point: Point, now: f64) {
        self.switch(place);
        let c = match (self.absorb, self.cursor) {
            (Some(_), Some(p)) => place.along(p),
            _ => place.along(point),
        };
        self.fx.push(Fx {
            kind: absorbed(&self.prm, 0.0),
            t0: now,
            c,
            tu: 0.0,
            tv: 0.0,
        });
        self.absorb = None;
        self.cursor = None;
        self.near = false;
    }

    /// control arrived on this screen through the edge, the pointer is at `point`.
    /// `tracked`: pointer updates will follow, the droplet is tethered to them;
    /// otherwise it just buds off a little way into the screen.
    pub fn emerge(&mut self, place: Place, point: Point, now: f64, tracked: bool) {
        self.switch(place);
        self.absorb = None;
        self.fx.retain(|f| matches!(f.kind, Kind::Spread { .. }));
        let u = place.u(point) / place.scale;
        self.fx.push(Fx {
            kind: Kind::Emerge,
            t0: now,
            c: place.along(point),
            tu: if tracked { u } else { u.max(DRIFT_U) },
            tv: 0.0,
        });
        self.cursor = tracked.then_some(point);
    }

    /// an emerging droplet is tethered to the pointer: keep feeding it
    pub fn wants_pointer(&self) -> bool {
        self.cursor.is_some() && self.fx.iter().any(|f| matches!(f.kind, Kind::Emerge))
    }

    /// control was handed back through the edge right away (no dwell on this side):
    /// a quick gulp stands in for the absorb phase, then the same spread as [`Self::crossed`]
    pub fn spread(&mut self, place: Place, point: Point, now: f64) {
        self.switch(place);
        self.absorb = None;
        self.fx.retain(|f| matches!(f.kind, Kind::Spread { .. }));
        self.fx.push(Fx {
            kind: absorbed(&self.prm, GULP_MS),
            t0: now,
            c: place.along(point),
            tu: 0.0,
            tv: 0.0,
        });
        self.cursor = None;
        self.near = false;
    }

    fn progress(&self, t0: f64, now: f64) -> f32 {
        clamp(((now - t0) as f32) / self.prm.dwell.max(1.0), 0.0, 1.0)
    }

    /// shapes to draw at `now`; drops effects that are over
    pub fn shapes(&mut self, now: f64) -> Vec<Shape> {
        let Some(place) = self.place else {
            return vec![];
        };
        let prm = self.prm;
        let cursor = self.cursor;
        let mut out = vec![];

        self.fx.retain_mut(|f| {
            if let (Some(p), Kind::Emerge | Kind::Cancel { .. }) = (cursor, f.kind) {
                f.tu = (place.u(p) / place.scale).min(TETHER_MAX);
                f.tv = clamp((place.along(p) - f.c) / place.scale, -TETHER_MAX, TETHER_MAX);
            }
            match fx_shape(f, &prm, now) {
                Some(s) => {
                    out.push(s);
                    true
                }
                None => false,
            }
        });

        if let Some(p) = cursor {
            let (lo, hi) = place.along_range();
            let c = clamp(place.along(p), lo, hi);
            if let Some(t0) = self.absorb {
                let st = absorb_state(self.progress(t0, now), &prm);
                out.push(Shape {
                    c,
                    h: st.h,
                    sig: st.sig,
                    drop: Some(Drop {
                        u: st.u,
                        v: 0.0,
                        a: st.a,
                        b: st.b,
                    }),
                    k: prm.goo,
                    op: 1.0,
                });
            } else if self.near && self.fx.iter().all(|f| matches!(f.kind, Kind::Spread { .. }))
            {
                let h = approach_h(place.u(p) / place.scale, &prm);
                if h > 0.3 {
                    out.push(Shape {
                        c,
                        h,
                        sig: 16.0,
                        drop: None,
                        k: prm.goo,
                        op: 1.0,
                    });
                }
            }
        }
        out
    }
}

/// meniscus height while the pointer approaches the edge
fn approach_h(u: f32, prm: &Params) -> f32 {
    if prm.approach <= 0.0 || u >= prm.approach {
        return 0.0;
    }
    let t = 1.0 - u / prm.approach;
    10.0 * t * t
}

fn fx_shape(f: &Fx, prm: &Params, now: f64) -> Option<Shape> {
    let r0 = prm.drop;
    let dt = (now - f.t0) as f32;
    match f.kind {
        Kind::Spread { gulp, .. } if dt < gulp => {
            let st = absorb_state(lerp(GULP_P0, 1.0, dt / gulp), prm);
            Some(Shape {
                c: f.c,
                h: st.h,
                sig: st.sig,
                drop: Some(Drop {
                    u: st.u,
                    v: 0.0,
                    a: st.a,
                    b: st.b,
                }),
                k: prm.goo,
                op: 1.0,
            })
        }
        Kind::Spread {
            h1,
            sig1,
            drop,
            gulp,
        } => {
            let dt = dt - gulp;
            let s = dt / prm.spread;
            if s >= 1.0 {
                return None;
            }
            let sig = lerp(sig1, 100.0, e_out_c(s));
            let wobble = 1.0 + 0.2 * (2.0 * std::f32::consts::PI * 1.7 * s).sin() * (1.0 - s).powi(2);
            let h = h1 * sig1 / sig * wobble;
            let sd = (s / 0.28).min(1.0);
            let drop = drop.filter(|_| sd < 1.0).map(|d| Drop {
                u: lerp(d.u, -d.b - 2.0, e_out_c(sd)),
                v: 0.0,
                ..d
            });
            Some(Shape {
                c: f.c,
                h,
                sig,
                drop,
                k: prm.goo,
                op: 1.0 - sstep(0.5, 1.0, s),
            })
        }
        Kind::Emerge => {
            let s = dt / prm.emerge;
            if s >= 1.0 {
                return None;
            }
            let g1 = e_out_c((s / 0.4).min(1.0));
            let mut sig = lerp(80.0, 15.0, g1);
            let mut h = lerp(1.5, 12.0, g1);
            if s > 0.45 {
                let t2 = (s - 0.45) / 0.55;
                h *= 1.0 - e_in_c(t2);
                sig += 8.0 * t2;
            }
            let q = clamp((s - 0.2) / 0.45, 0.0, 1.0);
            let mut rr = r0 * e_out_back(q);
            if s > 0.72 {
                rr *= 1.0 - 0.7 * e_in_c((s - 0.72) / 0.28);
            }
            let m = e_out_c(q);
            let drop = (rr > 0.3).then(|| Drop {
                u: lerp(rr * 0.3, f.tu, m),
                v: lerp(0.0, f.tv, m),
                a: rr,
                b: rr,
            });
            let k = if s < 0.5 {
                prm.goo
            } else {
                lerp(prm.goo, 2.0, clamp((s - 0.5) / 0.3, 0.0, 1.0))
            };
            let op = if s > 0.85 { 1.0 - (s - 0.85) / 0.15 } else { 1.0 };
            Some(Shape {
                c: f.c,
                h,
                sig,
                drop,
                k,
                op,
            })
        }
        Kind::Cancel { h, sig, r } => {
            let s = dt / CANCEL_MS;
            if s >= 1.0 {
                return None;
            }
            let rr = r * (1.0 - e_in_c(s));
            Some(Shape {
                c: f.c,
                h: h * (1.0 - e_out_c(s)),
                sig,
                drop: (rr > 0.3).then_some(Drop {
                    u: f.tu,
                    v: f.tv,
                    a: rr,
                    b: rr,
                }),
                k: lerp(prm.goo, 2.0, e_out_c(s)),
                op: 1.0,
            })
        }
    }
}
