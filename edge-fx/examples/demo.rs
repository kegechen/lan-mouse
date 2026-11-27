//! Plays the effect demo on the primary output's right edge (for eyeballing a backend):
//! `cargo run -p edge-fx --example demo` — stop with Ctrl+C. Logs at info level
//! (`RUST_LOG=debug` for every effect event).

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    std::env::set_var("LAN_MOUSE_INDICATOR_DEMO", "1");
    edge_fx::init();
    std::thread::park();
}
