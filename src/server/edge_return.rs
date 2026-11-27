//! `edge_return_only` 模式（见 [`crate::config::Config::edge_return_only`]）的簿记：
//! 本机正被哪个对端操控、它按住了哪些鼠标键、交回控制权的请求是否已被确认。
//!
//! 流程（例：Linux 被 Windows 操控，Windows 在 Linux 左边）：
//! 1. Windows 越界进来，发 `Enter` → [`EdgeReturn::entered`] 记下操控方；
//! 2. 它的指针移动被模拟到本机，指针撞上本机左边缘的被动 barrier，capture 报 `Begin`
//!    → [`EdgeReturn::begin_hand_back`] 判定可以交回，本机回发 `Enter`；
//! 3. 对端 emulation 侧收到 `Enter` 切回 Receiving，capture 侧在下一个事件释放
//!    （光标回到它那条边上），并回 `Ack` → [`EdgeReturn::acked`]。
//!
//! `Enter` 走 UDP 可能丢：只要对端还在往本机发输入，就说明它没收到，隔一小段重发
//! （[`EdgeReturn::input`] 返回 `true`）。对端重复收到 `Enter` 是幂等的。

use std::{
    collections::HashSet,
    fmt,
    time::{Duration, Instant},
};

use input_event::{Event, PointerEvent};
use lan_mouse_ipc::{ClientHandle, Position};

/// 对端最近一次输入在这个时间以内，才算"正在操控本机"。指针是被对端的输入推到
/// 边缘的，所以真正该交回时最近一次输入总是几毫秒前；本机自己的鼠标碰到边缘时
/// 对端早已没有输入，不会误交回。
const CONTROLLER_IDLE: Duration = Duration::from_secs(1);
/// 交回未确认、对端仍在发输入时，重发 `Enter` 的最小间隔。
const HANDBACK_RETRY: Duration = Duration::from_millis(50);
/// 超过这么久仍未确认就放弃，当作对端继续操控（例如对端是不认识交回的旧版本）。
const HANDBACK_TIMEOUT: Duration = Duration::from_secs(1);

/// 碰到边缘但不交回的原因（只用于日志）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// 该对端此刻没有在操控本机（本机自己的鼠标碰到了边缘，或对端已空闲）
    NotControlling,
    /// 最近一次移动不是朝这条边去的：指针本来就停在边上（上次交回时留下的），
    /// 合成器因窗口变化等原因重发了 pointer enter，并不是用户推到了边缘
    NotTowardEdge,
    /// 对端按着键或鼠标键（例如正在拖窗口贴边），交回会让它们卡在按下状态
    InputHeld,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotControlling => write!(f, "client is not controlling this device"),
            Refusal::NotTowardEdge => write!(f, "last motion was not towards this edge"),
            Refusal::InputHeld => write!(f, "a key or mouse button is held"),
        }
    }
}

fn towards(edge: Position, (dx, dy): (f64, f64)) -> bool {
    match edge {
        Position::Left => dx < 0.0,
        Position::Right => dx > 0.0,
        Position::Top => dy < 0.0,
        Position::Bottom => dy > 0.0,
    }
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    handle: ClientHandle,
    since: Instant,
    last_sent: Instant,
}

#[derive(Default, Debug)]
pub(crate) struct EdgeReturn {
    /// 正在操控本机的对端，及其最近一次输入的时刻
    controller: Option<(ClientHandle, Instant)>,
    /// 操控方当前按住的鼠标键
    buttons: HashSet<u32>,
    /// 操控方最近一次非零的指针移动 (dx, dy)
    last_motion: Option<(f64, f64)>,
    /// 已发出、尚未确认的交回
    pending: Option<Pending>,
}

impl EdgeReturn {
    /// `handle` 越界进入本机（发来 `Enter`）。对端在收到 `Ack` 前每个事件都重发
    /// `Enter`：返回 `true` 表示这是一次新的进入，而不是同一次进入的重发。
    pub(crate) fn entered(&mut self, handle: ClientHandle, now: Instant) -> bool {
        let fresh = !matches!(self.controller,
            Some((h, t)) if h == handle && now.duration_since(t) < CONTROLLER_IDLE);
        self.controller = Some((handle, now));
        self.buttons.clear();
        self.last_motion = None;
        self.pending = None;
        fresh
    }

    /// `handle` 在它那边收回了控制（发来 `Leave`，例如按了释放热键）。
    pub(crate) fn left(&mut self, handle: ClientHandle) {
        if matches!(self.controller, Some((h, _)) if h == handle) {
            self.controller = None;
            self.buttons.clear();
        }
    }

    /// 已模拟 `handle` 发来的一个输入事件。返回 `true` 表示应当重发交回请求。
    pub(crate) fn input(&mut self, handle: ClientHandle, event: &Event, now: Instant) -> bool {
        match *event {
            Event::Pointer(PointerEvent::Button { button, state, .. }) => {
                if state == 0 {
                    self.buttons.remove(&button);
                } else {
                    self.buttons.insert(button);
                }
            }
            Event::Pointer(PointerEvent::Motion { dx, dy, .. }) if dx != 0.0 || dy != 0.0 => {
                self.last_motion = Some((dx, dy));
            }
            _ => {}
        }
        match self.pending {
            Some(p) if p.handle == handle => {
                if now.duration_since(p.since) > HANDBACK_TIMEOUT {
                    self.pending = None;
                    self.controller = Some((handle, now));
                    false
                } else if now.duration_since(p.last_sent) >= HANDBACK_RETRY {
                    self.pending = Some(Pending {
                        last_sent: now,
                        ..p
                    });
                    true
                } else {
                    false
                }
            }
            _ => {
                self.controller = Some((handle, now));
                false
            }
        }
    }

    /// 指针碰到了 `handle` 那一侧（`edge`）的 barrier。可以交回时登记为待确认并返回
    /// `Ok`，调用方随即向它发 `Enter`。
    pub(crate) fn begin_hand_back(
        &mut self,
        handle: ClientHandle,
        edge: Position,
        keys_held: bool,
        now: Instant,
    ) -> Result<(), Refusal> {
        match self.controller {
            Some((h, t)) if h == handle && now.duration_since(t) < CONTROLLER_IDLE => {}
            _ => return Err(Refusal::NotControlling),
        }
        if !self.last_motion.is_some_and(|m| towards(edge, m)) {
            return Err(Refusal::NotTowardEdge);
        }
        if keys_held || !self.buttons.is_empty() {
            return Err(Refusal::InputHeld);
        }
        self.controller = None;
        self.pending = Some(Pending {
            handle,
            since: now,
            last_sent: now,
        });
        Ok(())
    }

    /// `handle` 回了 `Ack`。确认的是本机的交回请求时返回 `true`。
    pub(crate) fn acked(&mut self, handle: ClientHandle) -> bool {
        if matches!(self.pending, Some(p) if p.handle == handle) {
            self.pending = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: ClientHandle = 0;
    const OTHER: ClientHandle = 1;
    /// Windows 在 Linux 左边，barrier 在 Linux 左边缘
    const EDGE: Position = Position::Left;

    fn motion_by(dx: f64, dy: f64) -> Event {
        Event::Pointer(PointerEvent::Motion { time: 0, dx, dy })
    }

    /// 朝左边缘移动
    fn motion() -> Event {
        motion_by(-3.0, 0.0)
    }

    fn button(state: u32) -> Event {
        Event::Pointer(PointerEvent::Button {
            time: 0,
            button: 0x110,
            state,
        })
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// 被 WIN 操控着，指针被推到边缘 → 交回；WIN 确认后结束
    #[test]
    fn hands_back_to_the_controlling_peer() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        r.entered(WIN, t0);
        assert!(!r.input(WIN, &motion(), t0 + ms(10)));
        assert_eq!(r.begin_hand_back(WIN, EDGE, false, t0 + ms(12)), Ok(()));
        assert!(r.acked(WIN));
        assert!(!r.acked(WIN), "only the pending hand-back is acknowledged");
    }

    /// 本机自己的鼠标碰到边缘：没被操控、对端已空闲、或 barrier 属于别的对端，都不交回
    #[test]
    fn refuses_without_a_recent_controller() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, false, t0),
            Err(Refusal::NotControlling)
        );

        r.entered(WIN, t0);
        r.input(WIN, &motion(), t0);
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, false, t0 + Duration::from_secs(2)),
            Err(Refusal::NotControlling)
        );
        assert_eq!(
            r.begin_hand_back(OTHER, EDGE, false, t0 + ms(5)),
            Err(Refusal::NotControlling)
        );

        r.left(WIN);
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, false, t0 + ms(5)),
            Err(Refusal::NotControlling)
        );
    }

    /// 指针本来就停在左边缘（上次交回留下的），对端进来后先往右/上下移动时合成器
    /// 重发了 enter：不交回。只有朝这条边推过去才交回
    #[test]
    fn refuses_unless_moving_towards_the_edge() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        r.entered(WIN, t0);
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, false, t0 + ms(1)),
            Err(Refusal::NotTowardEdge),
            "no motion yet"
        );
        r.input(WIN, &motion_by(4.0, -1.0), t0 + ms(2));
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, false, t0 + ms(3)),
            Err(Refusal::NotTowardEdge)
        );
        r.input(WIN, &motion_by(0.0, 5.0), t0 + ms(4));
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, false, t0 + ms(5)),
            Err(Refusal::NotTowardEdge)
        );
        // 零位移不覆盖上一次的方向
        r.input(WIN, &motion_by(-2.0, 1.0), t0 + ms(6));
        r.input(WIN, &motion_by(0.0, 0.0), t0 + ms(7));
        assert_eq!(r.begin_hand_back(WIN, EDGE, false, t0 + ms(8)), Ok(()));

        // 其他三条边的方向
        for (edge, dx, dy) in [
            (Position::Right, 2.0, 0.0),
            (Position::Top, 0.0, -2.0),
            (Position::Bottom, 0.0, 2.0),
        ] {
            let mut r = EdgeReturn::default();
            r.entered(WIN, t0);
            r.input(WIN, &motion_by(-dx, -dy), t0);
            assert_eq!(
                r.begin_hand_back(WIN, edge, false, t0 + ms(1)),
                Err(Refusal::NotTowardEdge),
                "{edge}"
            );
            r.input(WIN, &motion_by(dx, dy), t0 + ms(2));
            assert_eq!(r.begin_hand_back(WIN, edge, false, t0 + ms(3)), Ok(()), "{edge}");
        }
    }

    /// 按着鼠标键拖到边缘（如拖窗口贴边）或按着键时不交回，松开后可以
    #[test]
    fn refuses_while_input_is_held() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        r.entered(WIN, t0);
        r.input(WIN, &button(1), t0 + ms(1));
        r.input(WIN, &motion(), t0 + ms(2));
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, false, t0 + ms(3)),
            Err(Refusal::InputHeld)
        );
        r.input(WIN, &button(0), t0 + ms(4));
        assert_eq!(
            r.begin_hand_back(WIN, EDGE, true, t0 + ms(5)),
            Err(Refusal::InputHeld)
        );
        assert_eq!(r.begin_hand_back(WIN, EDGE, false, t0 + ms(6)), Ok(()));
    }

    /// 交回后对端还在发输入 → 它没收到 Enter，按间隔重发；超时后放弃
    #[test]
    fn resends_while_the_peer_keeps_sending_then_gives_up() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        r.entered(WIN, t0);
        r.input(WIN, &motion(), t0);
        r.begin_hand_back(WIN, EDGE, false, t0).unwrap();

        assert!(!r.input(WIN, &motion(), t0 + ms(10)), "within the retry interval");
        assert!(r.input(WIN, &motion(), t0 + ms(60)));
        assert!(!r.input(WIN, &motion(), t0 + ms(80)));
        assert!(r.input(WIN, &motion(), t0 + ms(120)));

        // 1s 仍无确认：放弃，恢复跟踪操控方（下次碰边缘可再交回）
        assert!(!r.input(WIN, &motion(), t0 + ms(1200)));
        assert!(!r.acked(WIN));
        assert_eq!(r.begin_hand_back(WIN, EDGE, false, t0 + ms(1210)), Ok(()));
    }

    /// 对端收到 Ack 前重发的 Enter 不算新的进入；交回之后、空闲之后再进来才算
    #[test]
    fn repeated_enter_is_not_a_new_entry() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        assert!(r.entered(WIN, t0));
        assert!(!r.entered(WIN, t0 + ms(5)));
        assert!(r.entered(OTHER, t0 + ms(6)), "another peer");
        assert!(r.entered(WIN, t0 + ms(7)));
        r.input(WIN, &motion(), t0 + ms(8));
        r.begin_hand_back(WIN, EDGE, false, t0 + ms(9)).unwrap();
        assert!(r.entered(WIN, t0 + ms(40)), "re-entry after handing back");
        assert!(r.entered(WIN, t0 + Duration::from_secs(3)), "after being idle");
    }

    /// 对端重新越界进来会清掉未确认的交回，不再重发
    #[test]
    fn reentry_cancels_a_pending_hand_back() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        r.entered(WIN, t0);
        r.input(WIN, &motion(), t0);
        r.begin_hand_back(WIN, EDGE, false, t0).unwrap();
        r.entered(WIN, t0 + ms(30));
        assert!(!r.input(WIN, &motion(), t0 + ms(100)));
        assert!(!r.acked(WIN));
    }
}
