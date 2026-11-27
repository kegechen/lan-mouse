//! Per-pixel liquid renderer.
//!
//! Every shape is a signed distance field: a Gaussian pool on the edge and an
//! elliptic droplet, merged with a polynomial smooth minimum so they flow into
//! each other like a viscous liquid. A bevel height field derived from the
//! distance gives normals for diffuse + specular lighting (glossy gel look), and
//! a soft glow continues across the outline.

use crate::scene::{lerp, sstep, Place, Shape};
use crate::Edge;

pub(crate) struct Theme {
    /// color close to the edge
    pub deep: [f32; 3],
    /// color further in
    pub light: [f32; 3],
    pub glow: [f32; 3],
    pub glow_a: f32,
    pub spec: f32,
}

/// "aqua" from the prototype
pub(crate) const AQUA: Theme = Theme {
    deep: [18.0 / 255.0, 92.0 / 255.0, 250.0 / 255.0],
    light: [128.0 / 255.0, 208.0 / 255.0, 255.0 / 255.0],
    glow: [60.0 / 255.0, 150.0 / 255.0, 255.0 / 255.0],
    glow_a: 0.55,
    spec: 0.95,
};

/// rendered effect, positioned in the backend's device coordinates
#[derive(Default)]
pub(crate) struct Frame {
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
    /// premultiplied ARGB, `0xAARRGGBB` (little endian: B, G, R, A in memory)
    pub px: Vec<u32>,
}

const PAD: f32 = 22.0;
const U_CAP: f32 = 600.0;
const V_CAP: f32 = 270.0;

/// light from the upper left, screen space (x right, y down, z towards the viewer)
fn norm3(x: f32, y: f32, z: f32) -> [f32; 3] {
    let l = (x * x + y * y + z * z).sqrt();
    [x / l, y / l, z / l]
}

/// polynomial smooth min (iq): blends two distance fields, `k` = bridge width
fn smin(a: f32, b: f32, k: f32) -> f32 {
    if k <= 0.0 {
        return a.min(b);
    }
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    lerp(b, a, h) - k * h * (1.0 - h)
}

/// device-pixel rectangle (x0, y0, x1, y1) a shape can paint into, clipped to the output
fn shape_bounds(place: &Place, sh: &Shape) -> Option<(i32, i32, i32, i32)> {
    let s = place.scale;
    let mut u_max = sh.h;
    let mut v_ext = 3.2 * sh.sig;
    if let Some(d) = sh.drop {
        u_max = u_max.max(d.u + d.a.max(d.b));
        v_ext = v_ext.max(d.v.abs() + d.a.max(d.b));
    }
    let u_max = ((u_max + PAD).min(U_CAP) * s).ceil() as i32;
    let v_ext = (v_ext + PAD).min(V_CAP) * s;
    if u_max <= 0 {
        return None;
    }
    let o = &place.output;
    let (a0, a1) = ((sh.c - v_ext).floor() as i32, (sh.c + v_ext).ceil() as i32);
    let r = match place.edge {
        Edge::Left => (o.x, a0, o.x + u_max, a1),
        Edge::Right => (o.x + o.w - u_max, a0, o.x + o.w, a1),
        Edge::Top => (a0, o.y, a1, o.y + u_max),
        Edge::Bottom => (a0, o.y + o.h - u_max, a1, o.y + o.h),
    };
    let r = (
        r.0.max(o.x),
        r.1.max(o.y),
        r.2.min(o.x + o.w),
        r.3.min(o.y + o.h),
    );
    (r.0 < r.2 && r.1 < r.3).then_some(r)
}

#[derive(Default)]
pub(crate) struct Renderer {
    acc: Vec<[f32; 4]>,
    d: Vec<f32>,
    env: Vec<f32>,
    hg: Vec<f32>,
}

impl Renderer {
    /// renders `shapes` into `frame`; false if nothing is visible
    pub fn render(&mut self, place: &Place, shapes: &[Shape], th: &Theme, frame: &mut Frame) -> bool {
        let bounds: Vec<_> = shapes
            .iter()
            .filter_map(|sh| shape_bounds(place, sh).map(|b| (sh, b)))
            .collect();
        let Some(u) = bounds
            .iter()
            .map(|(_, b)| *b)
            .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
        else {
            return false;
        };
        let (fw, fh) = ((u.2 - u.0) as usize, (u.3 - u.1) as usize);
        self.acc.clear();
        self.acc.resize(fw * fh, [0.0; 4]);
        for (sh, b) in &bounds {
            self.shape(place, sh, *b, th, (u.0, u.1, fw));
        }

        frame.x = u.0;
        frame.y = u.1;
        frame.w = fw;
        frame.h = fh;
        frame.px.clear();
        frame.px.extend(self.acc.iter().map(|p| {
            let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            let a = c(p[3]);
            // premultiplied: a channel may never exceed alpha
            let (r, g, b) = (c(p[0]).min(a), c(p[1]).min(a), c(p[2]).min(a));
            a << 24 | r << 16 | g << 8 | b
        }));
        true
    }

    fn shape(
        &mut self,
        place: &Place,
        sh: &Shape,
        (x0, y0, x1, y1): (i32, i32, i32, i32),
        th: &Theme,
        (fx, fy, fw): (i32, i32, usize),
    ) {
        let s = place.scale;
        let inv = 1.0 / s;
        let (rw, rh) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let n = rw * rh;
        for buf in [&mut self.d, &mut self.env, &mut self.hg] {
            buf.clear();
            buf.resize(n, 0.0);
        }
        let sig_sq = sh.sig * sh.sig;
        let gw = 1.4 * sh.sig + 8.0;
        let gw2 = 2.0 * gw * gw;
        let pool_on = sstep(0.4, 2.5, sh.h);
        // bevel width: how far inside the outline the "dome" reaches full height
        let bev = 6.0 * s;
        let o = &place.output;

        // pass 1: signed distance (device px, < 0 inside) + glow envelope + bevel height
        for j in 0..rh {
            let py = (y0 + j as i32) as f32 + 0.5;
            for i in 0..rw {
                let px = (x0 + i as i32) as f32 + 0.5;
                let (ud, along) = match place.edge {
                    Edge::Left => (px - o.x as f32, py),
                    Edge::Right => ((o.x + o.w) as f32 - px, py),
                    Edge::Top => (py - o.y as f32, px),
                    Edge::Bottom => ((o.y + o.h) as f32 - py, px),
                };
                let (u, v) = (ud * inv, (along - sh.c) * inv);
                // the pool only depends on v: cheap enough to not bother caching per row
                let g = (-v * v / (2.0 * sig_sq)).exp();
                let h = sh.h * g;
                let dh = -sh.h * v / sig_sq * g;
                let nrm = 1.0 / (1.0 + dh * dh).sqrt();
                let mut d = (u - h + 0.8) * nrm;
                let mut env = (-v * v / gw2).exp() * pool_on;
                if let Some(dr) = sh.drop {
                    let du = (u - dr.u) / dr.a;
                    let dv = (v - dr.v) / dr.b;
                    d = smin(d, ((du * du + dv * dv).sqrt() - 1.0) * dr.a.min(dr.b), sh.k);
                    let (ex, ey) = (u - dr.u, v - dr.v);
                    let rr = 2.2 * dr.a.max(dr.b);
                    env = env.max((-(ex * ex + ey * ey) / (2.0 * rr * rr)).exp());
                }
                let k = j * rw + i;
                self.d[k] = d * s;
                self.env[k] = env;
                self.hg[k] = sstep(0.0, bev, -d * s);
            }
        }

        // pass 2: shading; normals from the bevel height field's gradient
        let l = norm3(-0.5, -0.75, 0.75);
        let hv = norm3(l[0], l[1], l[2] + 1.0);
        for j in 0..rh {
            for i in 0..rw {
                let k = j * rw + i;
                let d = self.d[k];
                let a_in = (0.5 - d).clamp(0.0, 1.0) * 0.96;
                // continuous across the outline (the body covers it inside); cutting it off at
                // d = 0 leaves a brightness step that shows up as dashes along straight outlines
                let glow_a = th.glow_a * (-d.max(0.0) / (5.0 * s)).exp() * self.env[k];
                if a_in <= 0.0 && glow_a < 0.004 {
                    continue;
                }
                let mut body = [0.0f32; 3];
                if a_in > 0.0 {
                    let hl = self.hg[if i > 0 { k - 1 } else { k }];
                    let hr = self.hg[if i + 1 < rw { k + 1 } else { k }];
                    let hu = self.hg[if j > 0 { k - rw } else { k }];
                    let hd = self.hg[if j + 1 < rh { k + rw } else { k }];
                    let nv = norm3((hl - hr) * bev * 0.4, (hu - hd) * bev * 0.4, 1.0);
                    let diff = (nv[0] * l[0] + nv[1] * l[1] + nv[2] * l[2]).max(0.0);
                    let spec = (nv[0] * hv[0] + nv[1] * hv[1] + nv[2] * hv[2])
                        .max(0.0)
                        .powi(60)
                        * th.spec;
                    let px = (x0 + i as i32) as f32 + 0.5;
                    let py = (y0 + j as i32) as f32 + 0.5;
                    let ud = match place.edge {
                        Edge::Left => px - o.x as f32,
                        Edge::Right => (o.x + o.w) as f32 - px,
                        Edge::Top => py - o.y as f32,
                        Edge::Bottom => (o.y + o.h) as f32 - py,
                    };
                    // deeper near the edge, lighter further in
                    let f = 0.4 + 0.6 * (ud * inv / 24.0).clamp(0.0, 1.0);
                    let hgk = self.hg[k];
                    let shade = (0.62 + 0.5 * diff) * (0.84 + 0.16 * hgk) + 0.12 * hgk;
                    for c in 0..3 {
                        body[c] = (lerp(th.deep[c], th.light[c], f) * shade + spec).min(1.0);
                    }
                }
                let a = (a_in + glow_a * (1.0 - a_in)) * sh.op;
                let gk = glow_a * (1.0 - a_in);
                let src = [
                    (body[0] * a_in + th.glow[0] * gk) * sh.op,
                    (body[1] * a_in + th.glow[1] * gk) * sh.op,
                    (body[2] * a_in + th.glow[2] * gk) * sh.op,
                    a,
                ];
                // composite over what earlier shapes drew (premultiplied)
                let fi = ((y0 - fy) as usize + j) * fw + (x0 - fx) as usize + i;
                let dst = &mut self.acc[fi];
                for c in 0..4 {
                    dst[c] = src[c] + dst[c] * (1.0 - a);
                }
            }
        }
    }
}
