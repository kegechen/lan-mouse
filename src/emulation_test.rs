use crate::config::Config;
use input_emulation::{InputEmulation, InputEmulationError};
use input_event::{Event, KeyboardEvent, PointerEvent};
use std::f64::consts::PI;
use std::time::{Duration, Instant};

const FREQUENCY_HZ: f64 = 1.0;
const RADIUS: f64 = 100.0;

/// 键盘注入测试：`LAN_MOUSE_TEST_KEYS` 为逗号分隔的 evdev keycode 序列，
/// `N` = 按下并松开，`+N` = 只按下，`-N` = 只松开（例：Shift+A 写成 `+42,30,-42`）。
/// 敲完即退出，不跑指针画圈。
async fn run_key_test(emulation: &mut InputEmulation, spec: &str) -> Result<(), InputEmulationError> {
    let mut events = Vec::new();
    for token in spec.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let (press, release, code) = match token.as_bytes()[0] {
            b'+' => (true, false, &token[1..]),
            b'-' => (false, true, &token[1..]),
            _ => (true, true, token),
        };
        let Ok(key) = code.parse::<u32>() else {
            log::warn!("LAN_MOUSE_TEST_KEYS: ignoring invalid token {token:?}");
            continue;
        };
        if press {
            events.push((key, 1u8));
        }
        if release {
            events.push((key, 0u8));
        }
    }
    log::info!("key test: {} key events", events.len());
    for (key, state) in events {
        let event = Event::Keyboard(KeyboardEvent::Key { time: 0, key, state });
        emulation.consume(event, 0).await?;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    emulation.terminate().await;
    Ok(())
}

pub async fn run(config: Config) -> Result<(), InputEmulationError> {
    log::info!("running input emulation test");

    let backend = config.emulation_backend.map(|b| b.into());
    let mut emulation = InputEmulation::new(backend).await?;
    emulation.create(0).await;

    if let Ok(spec) = std::env::var("LAN_MOUSE_TEST_KEYS") {
        return run_key_test(&mut emulation, &spec).await;
    }

    let start = Instant::now();
    let mut offset = (0, 0);
    loop {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let elapsed = start.elapsed();
        let elapsed_sec_f64 = elapsed.as_secs_f64();
        let second_fraction = elapsed_sec_f64 - elapsed_sec_f64 as u64 as f64;
        let radians = second_fraction * 2. * PI * FREQUENCY_HZ;
        let new_offset_f = (radians.cos() * RADIUS * 2., (radians * 2.).sin() * RADIUS);
        let new_offset = (new_offset_f.0 as i32, new_offset_f.1 as i32);
        if new_offset != offset {
            let relative_motion = (new_offset.0 - offset.0, new_offset.1 - offset.1);
            offset = new_offset;
            let (dx, dy) = (relative_motion.0 as f64, relative_motion.1 as f64);
            let event = Event::Pointer(PointerEvent::Motion { time: 0, dx, dy });
            emulation.consume(event, 0).await?;
        }
    }
}
