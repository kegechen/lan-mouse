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
//!
//! 配了 dwell 时间（[`crate::config::Config::edge_return_dwell`]）则第 2 步不立刻交回：
//! 指针要在边缘上停够这么久才交回（与 Windows 越界进来时的停留倒计时对称，防止
//! 蹭到边就被抢走）。期间指针离开边缘（`End`）超过 [`DWELL_GRACE`] 就取消，手抖的
//! 短暂离开不算。见 [`EdgeReturn::begin_dwell`] / [`EdgeReturn::dwell_due`]。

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
/// dwell 期间指针离开边缘不超过这么久又回来，当作手抖，继续计时。
/// 本机的 barrier 只有 1px 宽，推在边上的手稍微晃一下指针就会离开它；
/// Windows 那边同样给了几像素的容差。
pub(crate) const DWELL_GRACE: Duration = Duration::from_millis(150);

/// dwell 动画的位置（edge-fx 的输出矩形与光标点），没有就不播动画
pub(crate) type FxAt = Option<(edge_fx::Rect, edge_fx::Point)>;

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
    /// dwell 没停够：指针在时间到之前离开了边缘
    OffEdge,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotControlling => write!(f, "client is not controlling this device"),
            Refusal::NotTowardEdge => write!(f, "last motion was not towards this edge"),
            Refusal::InputHeld => write!(f, "a key or mouse button is held"),
            Refusal::OffEdge => write!(f, "the pointer left the edge before the dwell time was over"),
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

/// 指针已碰到边缘、正在停留计时
#[derive(Clone, Copy, Debug)]
struct Dwell {
    handle: ClientHandle,
    edge: Position,
    /// 停够了的时刻
    deadline: Instant,
    /// 指针离开边缘的时刻（此刻在边缘上则为 `None`）
    off_since: Option<Instant>,
    /// 开始时的 [`EdgeReturn::epoch`]：对端中途重新进入 / 收回控制就作废
    epoch: u64,
    fx: FxAt,
}

/// 一次 dwell 的结局
#[derive(Debug, PartialEq)]
pub(crate) struct DwellEnd {
    pub(crate) handle: ClientHandle,
    pub(crate) edge: Position,
    pub(crate) fx: FxAt,
    /// `Ok`：可以交回，已登记为待确认（调用方随即向对端发 `Enter`）
    pub(crate) result: Result<(), Refusal>,
}

/// [`EdgeReturn::begin_dwell`] 的结果
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DwellStart {
    /// 新开始的计时
    Started,
    /// 手抖离开又回来，接着原来的计时
    Resumed,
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
    /// 正在停留计时的 dwell
    dwell: Option<Dwell>,
    /// 每次对端进入 / 收回控制加一，用来作废进行中的 dwell
    epoch: u64,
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
        self.epoch += 1;
        fresh
    }

    /// `handle` 在它那边收回了控制（发来 `Leave`，例如按了释放热键）。
    pub(crate) fn left(&mut self, handle: ClientHandle) {
        if matches!(self.controller, Some((h, _)) if h == handle) {
            self.controller = None;
            self.buttons.clear();
            self.epoch += 1;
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

    /// 指针碰到 `handle` 那一侧（`edge`）的 barrier 时，现在该不该交回
    fn check_hand_back(
        &self,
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
        Ok(())
    }

    /// 交回：本机不再是被操控方，等对端 `Ack`
    fn commit_hand_back(&mut self, handle: ClientHandle, now: Instant) {
        self.controller = None;
        self.dwell = None;
        self.pending = Some(Pending {
            handle,
            since: now,
            last_sent: now,
        });
    }

    /// 指针碰到了 `handle` 那一侧（`edge`）的 barrier。可以交回时登记为待确认并返回
    /// `Ok`，调用方随即向它发 `Enter`。（没有 dwell 时间时用；有的话走
    /// [`Self::begin_dwell`]。）
    pub(crate) fn begin_hand_back(
        &mut self,
        handle: ClientHandle,
        edge: Position,
        keys_held: bool,
        now: Instant,
    ) -> Result<(), Refusal> {
        self.check_hand_back(handle, edge, keys_held, now)?;
        self.commit_hand_back(handle, now);
        Ok(())
    }

    /// 指针碰到了 `handle` 那一侧（`edge`）的 barrier，要停够 `dwell` 才交回。
    /// 该交回时开始计时（`fx` 是动画位置，结局时原样带回）；已经在这条边上计时、
    /// 只是手抖离开又回来时接着计，不重来。
    pub(crate) fn begin_dwell(
        &mut self,
        handle: ClientHandle,
        edge: Position,
        keys_held: bool,
        now: Instant,
        dwell: Duration,
        fx: FxAt,
    ) -> Result<DwellStart, Refusal> {
        if let Some(d) = self.dwell.as_mut() {
            if d.handle == handle && d.edge == edge && d.epoch == self.epoch {
                d.off_since = None;
                return Ok(DwellStart::Resumed);
            }
        }
        self.check_hand_back(handle, edge, keys_held, now)?;
        self.dwell = Some(Dwell {
            handle,
            edge,
            deadline: now + dwell,
            off_since: None,
            epoch: self.epoch,
            fx,
        });
        Ok(DwellStart::Started)
    }

    /// 指针离开了 `handle` 的 barrier（dwell 期间才有意义）。
    pub(crate) fn pointer_left(&mut self, handle: ClientHandle, now: Instant) {
        if let Some(d) = self.dwell.as_mut().filter(|d| d.handle == handle) {
            d.off_since.get_or_insert(now);
        }
    }

    /// 放弃进行中的 dwell（capture 重启后指针在哪不再可知）。有就返回 `true`。
    pub(crate) fn cancel_dwell(&mut self) -> bool {
        self.dwell.take().is_some()
    }

    /// 进行中的 dwell 下一次需要处理的时刻：停够了，或离开边缘的容差用完。
    pub(crate) fn dwell_wake(&self) -> Option<Instant> {
        let d = self.dwell.as_ref()?;
        Some(
            d.off_since
                .map_or(d.deadline, |off| d.deadline.min(off + DWELL_GRACE)),
        )
    }

    /// 到了 [`Self::dwell_wake`] 的时刻就结算这次 dwell：停够了且没有异常则登记交回
    /// （调用方随即向对端发 `Enter`），否则取消。没到点返回 `None`。
    /// `keys_held(handle)`：对端此刻是否按着键。
    pub(crate) fn dwell_due(
        &mut self,
        keys_held: impl FnOnce(ClientHandle) -> bool,
        now: Instant,
    ) -> Option<DwellEnd> {
        if now < self.dwell_wake()? {
            return None;
        }
        let d = self.dwell.take()?;
        let result = if d.off_since.is_some() {
            Err(Refusal::OffEdge)
        } else if d.epoch != self.epoch || !matches!(self.controller, Some((h, _)) if h == d.handle)
        {
            // 中途对端重新进入或收回了控制权
            Err(Refusal::NotControlling)
        } else if keys_held(d.handle) || !self.buttons.is_empty() {
            Err(Refusal::InputHeld)
        } else {
            self.commit_hand_back(d.handle, now);
            Ok(())
        };
        Some(DwellEnd {
            handle: d.handle,
            edge: d.edge,
            fx: d.fx,
            result,
        })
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

    const DWELL: Duration = Duration::from_millis(300);

    /// 被 WIN 操控着、朝左边缘推到底的 EdgeReturn
    fn pushing(t0: Instant) -> EdgeReturn {
        let mut r = EdgeReturn::default();
        r.entered(WIN, t0);
        r.input(WIN, &motion(), t0);
        r
    }

    fn start(r: &mut EdgeReturn, now: Instant) -> Result<DwellStart, Refusal> {
        r.begin_dwell(WIN, EDGE, false, now, DWELL, None)
    }

    fn due(r: &mut EdgeReturn, now: Instant) -> Option<Result<(), Refusal>> {
        r.dwell_due(|_| false, now).map(|e| e.result)
    }

    /// 停够了才交回；之前不动，交回后与立即交回一样等 Ack
    #[test]
    fn dwell_hands_back_only_once_it_is_over() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        assert_eq!(start(&mut r, t0 + ms(10)), Ok(DwellStart::Started));
        assert_eq!(r.dwell_wake(), Some(t0 + ms(310)));
        assert_eq!(due(&mut r, t0 + ms(200)), None);
        assert_eq!(due(&mut r, t0 + ms(309)), None);
        let end = r.dwell_due(|_| false, t0 + ms(310)).expect("over");
        assert_eq!((end.handle, end.edge, end.result), (WIN, EDGE, Ok(())));
        assert_eq!(r.dwell_wake(), None, "the dwell is settled");
        assert!(r.acked(WIN), "now waiting for the peer's Ack");
    }

    /// 与立即交回同样的前置条件：没被操控、没朝边缘推、按着键都不开始计时
    #[test]
    fn dwell_does_not_start_when_a_hand_back_would_be_refused() {
        let t0 = Instant::now();
        let mut r = EdgeReturn::default();
        assert_eq!(start(&mut r, t0), Err(Refusal::NotControlling));
        r.entered(WIN, t0);
        assert_eq!(start(&mut r, t0 + ms(1)), Err(Refusal::NotTowardEdge));
        r.input(WIN, &motion(), t0 + ms(2));
        assert_eq!(
            r.begin_dwell(WIN, EDGE, true, t0 + ms(3), DWELL, None),
            Err(Refusal::InputHeld)
        );
        assert_eq!(r.dwell_wake(), None);
    }

    /// 指针离开边缘超过容差：取消，不交回
    #[test]
    fn dwell_is_cancelled_when_the_pointer_stays_off_the_edge() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        start(&mut r, t0).unwrap();
        r.pointer_left(WIN, t0 + ms(100));
        assert_eq!(r.dwell_wake(), Some(t0 + ms(100) + DWELL_GRACE));
        assert_eq!(due(&mut r, t0 + ms(240)), None);
        assert_eq!(due(&mut r, t0 + ms(250)), Some(Err(Refusal::OffEdge)));
        assert_eq!(r.dwell_wake(), None);
        assert!(!r.acked(WIN), "nothing was handed back");
    }

    /// 手抖：很快又回到边缘就接着原来的计时，不重来也不取消
    #[test]
    fn dwell_survives_a_brief_jitter_off_the_edge() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        start(&mut r, t0).unwrap();
        r.pointer_left(WIN, t0 + ms(100));
        r.input(WIN, &motion_by(1.0, 0.0), t0 + ms(101));
        r.input(WIN, &motion(), t0 + ms(140));
        assert_eq!(start(&mut r, t0 + ms(150)), Ok(DwellStart::Resumed));
        assert_eq!(r.dwell_wake(), Some(t0 + ms(300)), "the original deadline");
        assert_eq!(due(&mut r, t0 + ms(300)), Some(Ok(())));
    }

    /// 时间到的那一刻指针不在边缘上：不交回
    #[test]
    fn dwell_needs_the_pointer_on_the_edge_when_it_is_over() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        start(&mut r, t0).unwrap();
        r.pointer_left(WIN, t0 + ms(280));
        assert_eq!(due(&mut r, t0 + ms(300)), Some(Err(Refusal::OffEdge)));
    }

    /// 手完全不动（没有任何输入）停够 dwell 也照样交回，哪怕 dwell 比"操控方空闲"
    /// 的判定时间还长
    #[test]
    fn dwell_longer_than_the_idle_time_still_hands_back() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        r.begin_dwell(WIN, EDGE, false, t0, Duration::from_secs(3), None)
            .unwrap();
        assert_eq!(due(&mut r, t0 + Duration::from_secs(3)), Some(Ok(())));
    }

    /// 计时期间按下了鼠标键 / 键盘键：到点也不交回
    #[test]
    fn dwell_does_not_hand_back_while_input_is_held() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        start(&mut r, t0).unwrap();
        r.input(WIN, &button(1), t0 + ms(100));
        assert_eq!(due(&mut r, t0 + ms(300)), Some(Err(Refusal::InputHeld)));

        let mut r = pushing(t0);
        start(&mut r, t0).unwrap();
        let end = r.dwell_due(|h| h == WIN, t0 + ms(300)).unwrap();
        assert_eq!(end.result, Err(Refusal::InputHeld));
    }

    /// 计时期间对端收回控制权或重新进入：作废
    #[test]
    fn dwell_is_void_when_the_peer_leaves_or_reenters() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        start(&mut r, t0).unwrap();
        r.left(WIN);
        assert_eq!(due(&mut r, t0 + ms(300)), Some(Err(Refusal::NotControlling)));

        let mut r = pushing(t0);
        start(&mut r, t0).unwrap();
        r.entered(WIN, t0 + ms(100));
        r.input(WIN, &motion(), t0 + ms(110));
        assert_eq!(due(&mut r, t0 + ms(300)), Some(Err(Refusal::NotControlling)));
        // 重新进入后可以再开始
        assert_eq!(start(&mut r, t0 + ms(320)), Ok(DwellStart::Started));
    }

    /// 动画位置随结局原样带回
    #[test]
    fn dwell_hands_the_animation_position_back() {
        let t0 = Instant::now();
        let mut r = pushing(t0);
        let at = Some((edge_fx::Rect { x: 0, y: 0, w: 1920, h: 1080 }, (0, 500)));
        r.begin_dwell(WIN, EDGE, false, t0, DWELL, at).unwrap();
        assert_eq!(r.dwell_due(|_| false, t0 + DWELL).unwrap().fx, at);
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
