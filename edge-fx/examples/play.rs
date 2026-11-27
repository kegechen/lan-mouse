//! Plays one effect event, for checking a backend without a peer:
//! `cargo run -p edge-fx --example play -- <spread|emerge|crossed|seen-spread|seen-emerge> <left|right|top|bottom> X Y`
//! (X, Y in the backend's API coordinates: logical px on Wayland, root px on X11).
//! `seen-*` reports the position through `edge_fx::seen` and posts the event
//! without one, like the layer-shell capture does.

use std::time::Duration;

use edge_fx::{Edge, Event, Rect};

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();
    let args: Vec<String> = std::env::args().collect();
    let kind = args.get(1).map_or("spread", |s| s.as_str());
    let edge = match args.get(2).map_or("left", |s| s.as_str()) {
        "right" => Edge::Right,
        "top" => Edge::Top,
        "bottom" => Edge::Bottom,
        _ => Edge::Left,
    };
    let num = |i: usize, d: i32| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let point = (num(3, 0), num(4, 480));
    let output = Rect {
        x: num(5, 0),
        y: num(6, 0),
        w: num(7, 1440),
        h: num(8, 960),
    };

    edge_fx::init();
    std::thread::sleep(Duration::from_millis(400));
    let at = Some((output, point));
    let ev = match kind {
        "emerge" => Event::Emerge { edge, at },
        "crossed" => Event::Crossed { edge, output, point },
        "seen-spread" | "seen-emerge" => {
            edge_fx::seen(output, point);
            if kind == "seen-spread" {
                Event::Spread { edge, at: None }
            } else {
                Event::Emerge { edge, at: None }
            }
        }
        _ => Event::Spread { edge, at },
    };
    edge_fx::post(ev);
    std::thread::sleep(Duration::from_millis(1500));
}
