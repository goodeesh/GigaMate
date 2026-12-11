//! Frame-rate-independent smooth scrolling for GPUI scroll containers.
//!
//! Modeled on the scroll stacks of GTK4 (`GtkKineticScrolling`) and macOS:
//!
//! * **Mouse wheel** — exponential glide toward the accumulated target
//!   (rate 18/s, ~90% of each notch in ~125ms): crisp and mechanical, the
//!   way a wheel should feel.
//! * **Touchpad, fingers down** — direct 1:1 tracking (zero servo lag, zero
//!   feedforward overshoot). Content stays physically anchored to the user's
//!   fingers, matching GTK4, Chromium, and macOS.
//! * **Touchpad lift (`TouchPhase::Ended` via Wayland `wl_pointer.axis_stop`)** —
//!   exact analytical exponential kinetic fling (`y'' = −k·y'`), launched
//!   from a 100ms recency window with a 45ms stillness cutoff (so stopping
//!   your fingers before lifting never launches a false fling) and GTK4-style
//!   velocity chaining for consecutive flicks in the same direction.
//! * **Two-finger hold (`TouchPhase::Started` via Wayland
//!   `zwp_pointer_gesture_hold_v1`)** — immediately halts a coasting fling
//!   the instant two fingers rest on the touchpad.
//! * **Page edges** — flings stop cleanly at page edges (optional GTK4-style
//!   rubber-band overshoot is implemented but disabled via
//!   [`OVERSHOOT_ENTRY_VELOCITY`]).
//!
//! Set `GIGAMATE_SCROLL_DEBUG=1` to log input events and frame cadence.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Instant;

use gpui::{
    div, point, prelude::*, px, App, Div, ElementId, ScrollDelta, ScrollEvent, ScrollHandle,
    TouchPhase, Window,
};

// --- Tuning knobs (all frame-rate independent) -------------------------------

/// Wheel glide: exponential approach rate (1/s) — ~90% of a notch in ~125ms.
/// Crisp and mechanical for discrete mouse wheels.
const WHEEL_RATE: f32 = 18.0;

/// Fling deceleration `k` in `y'' = −k·y'` (1/s). GTK4 uses 4.0 (τ = 250ms);
/// browsers use ~3.0–3.5. 3.8 gives a silky, controlled coast at 1:1 logical px.
const FLING_FRICTION: f32 = 3.8;

/// Fling stops when velocity decays below this (px/s).
const FLING_STOP_VELOCITY: f32 = 15.0;

/// Minimum flick velocity to launch a fling (px/s, at 1:1 logical pixels).
const FLING_MIN_LAUNCH_VELOCITY: f32 = 60.0;

/// Fling velocity cap (px/s).
const FLING_MAX_VELOCITY: f32 = 5000.0;

/// Consecutive-flick chaining: fraction of the remembered coast velocity
/// added to a same-direction flick (GTK4-style velocity accumulation).
const FLING_CHAIN_BOOST: f32 = 0.45;

/// Max pause (s) between grabbing a fling and launching the next flick for
/// chaining to apply.
const FLING_CHAIN_WINDOW_SECS: f32 = 0.250;

/// Velocity estimation window for the fling (s).
const VELOCITY_WINDOW_SECS: f32 = 0.100;

/// If fingers were motionless for longer than this (s) before lifting, treat
/// the release as a deliberate stop rather than a flick.
const STILLNESS_CUTOFF_SECS: f32 = 0.045;

/// Fallback lift timeout (s) ONLY for platforms that do not emit
/// `TouchPhase::Ended` (e.g. X11). Wayland uses real `wl_pointer.axis_stop`.
const FALLBACK_LIFT_SECS: f32 = 0.055;

/// Rubber-band overshoot: max travel (px) and critically damped spring rate
/// (rad/s). GTK4: `MAX_OVERSHOOT_DISTANCE 100`, `OVERSHOOT_FRICTION 20 / 2`.
const OVERSHOOT_MAX_PX: f32 = 100.0;
const OVERSHOOT_OMEGA: f32 = 10.0;

/// Fling hitting a bound bounces only if still faster than this (px/s);
/// otherwise it stops dead at the edge. `f32::INFINITY` disables the
/// rubber-band entirely — set back to ~300.0 (GTK4's feel) to re-enable.
const OVERSHOOT_ENTRY_VELOCITY: f32 = f32::INFINITY;

/// Rubber-band spring entry velocity cap (px/s).
const OVERSHOOT_ENTRY_VELOCITY_CAP: f32 = 3000.0;

/// How fast a canceled (grabbed) rubber band retracts (1/s).
const OVERSHOOT_CANCEL_RATE: f32 = 20.0;

/// Wheel glide settle thresholds: within ε px of target and below this velocity.
const SETTLE_EPS_PX: f32 = 0.25;
const SETTLE_VELOCITY: f32 = 20.0;

/// Commit threshold: don't touch the handle for sub-pixel differences (px).
const COMMIT_EPS_PX: f32 = 0.05;

// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum ScrollMode {
    Idle,
    /// Exponential glide for discrete mouse-wheel notches.
    WheelGlide,
    /// Fallback waiting-for-lift state on non-Wayland backends without AxisStop.
    TouchWaitLift,
    /// Kinetic coast after touchpad finger lift.
    Fling,
    /// Rubber-band spring back past a bound.
    Overshoot,
}

struct SmoothScrollState {
    mode: ScrollMode,
    animating: bool,
    /// Input target: integral of deltas, clamped to bounds.
    target_y: f32,
    /// Offset we last committed to the handle.
    displayed_y: f32,
    /// Display velocity (px/s), for debug/settle checks.
    velocity_y: f32,
    /// Current fling velocity (px/s, down = negative).
    fling_velocity_y: f32,
    /// Coast velocity remembered when a fling is grabbed, for chaining.
    chain_velocity_y: f32,
    /// When the fling was grabbed (chaining expires after FLING_CHAIN_WINDOW_SECS).
    chain_time: Option<Instant>,
    /// Rubber-band translation (px; + = past top bound, − = past bottom).
    overshoot_y: f32,
    /// Rubber-band translation velocity (px/s).
    overshoot_velocity_y: f32,
    /// Recent (time, delta) pairs for fling velocity estimation.
    history: VecDeque<(Instant, f32)>,
    last_touch: Option<Instant>,
    last_frame: Option<Instant>,
    // Debug cadence accumulator.
    debug_frames: u32,
    debug_dt_sum: f32,
    debug_dt_max: f32,
    debug_last_report: Option<Instant>,
}

impl Default for SmoothScrollState {
    fn default() -> Self {
        Self {
            mode: ScrollMode::Idle,
            animating: false,
            target_y: 0.0,
            displayed_y: 0.0,
            velocity_y: 0.0,
            fling_velocity_y: 0.0,
            chain_velocity_y: 0.0,
            chain_time: None,
            overshoot_y: 0.0,
            overshoot_velocity_y: 0.0,
            history: VecDeque::new(),
            last_touch: None,
            last_frame: None,
            debug_frames: 0,
            debug_dt_sum: 0.0,
            debug_dt_max: 0.0,
            debug_last_report: None,
        }
    }
}

/// Smooth-scrolling controller backed by a GPUI [`ScrollHandle`].
///
/// Store one per scrollable container (in page/app state) and wrap the
/// container's content with [`SmoothScroll::wrap`].
#[derive(Clone)]
pub struct SmoothScroll {
    handle: ScrollHandle,
    state: Rc<RefCell<SmoothScrollState>>,
}

impl Default for SmoothScroll {
    fn default() -> Self {
        Self::new()
    }
}

impl SmoothScroll {
    pub fn new() -> Self {
        Self {
            handle: ScrollHandle::new(),
            state: Rc::new(RefCell::new(SmoothScrollState::default())),
        }
    }

    /// Wrap `content` in a vertical scroll viewport with wheel smoothing,
    /// direct 1:1 touchpad tracking, kinetic fling and optional rubber-band.
    pub fn wrap(&self, id: impl Into<ElementId>, content: Div) -> Div {
        let controller = self.clone();
        let translation = self.translation_y();
        div()
            .relative()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(translation))
                    .size_full()
                    .child(
                        div()
                            .id(id)
                            .size_full()
                            .min_w(px(0.0))
                            .min_h(px(0.0))
                            .overflow_y_scroll()
                            .track_scroll(&self.handle)
                            .child(
                                content.min_h_full().on_scroll(
                                    move |event: &ScrollEvent,
                                          window: &mut Window,
                                          cx: &mut App| {
                                        controller.on_scroll(event, window, cx);
                                    },
                                ),
                            ),
                    ),
            )
    }

    /// Current rubber-band translation for the clip window (px).
    fn translation_y(&self) -> f32 {
        self.state.borrow().overshoot_y
    }

    /// Estimate touchpad release velocity (px/s) at `now` from recent deltas.
    ///
    /// Returns `0.0` if the fingers were stationary for longer than
    /// [`STILLNESS_CUTOFF_SECS`] before lifting, and trims samples before any
    /// direction reversal so quick back-and-forth adjustments stay clean.
    fn release_velocity(history: &VecDeque<(Instant, f32)>, now: Instant) -> f32 {
        let Some(&(newest_t, newest_d)) = history.back() else {
            return 0.0;
        };
        if now.duration_since(newest_t).as_secs_f32() > STILLNESS_CUTOFF_SECS {
            return 0.0;
        }

        let dir = newest_d.signum();
        let mut sum = 0.0_f32;
        let mut oldest_t = newest_t;
        let mut count = 0_u32;

        for &(t, d) in history.iter().rev() {
            if now.duration_since(t).as_secs_f32() > VELOCITY_WINDOW_SECS {
                break;
            }
            if d.abs() > f32::EPSILON && d.signum() != dir {
                break;
            }
            sum += d;
            oldest_t = t;
            count += 1;
        }

        if count == 0 {
            return 0.0;
        }
        // Include `now` in the span so a brief deceleration before lift
        // naturally tapers the launch velocity instead of over-flinging.
        let span = now.duration_since(oldest_t).as_secs_f32().max(0.012);
        sum / span
    }

    fn on_scroll(&self, event: &ScrollEvent, window: &mut Window, cx: &mut App) {
        let max_y = f32::from(self.handle.max_offset().y).max(0.0);
        let min_offset_y = -max_y;
        let offset = self.handle.offset();
        let current_y = f32::from(offset.y);
        let now = Instant::now();

        match event.delta {
            ScrollDelta::Lines(_) => {
                let delta_y = f32::from(event.delta.pixel_delta(window.line_height()).y);
                if delta_y.abs() < f32::EPSILON {
                    return;
                }
                cx.stop_propagation();
                if debug_enabled() {
                    eprintln!("[scroll] wheel dy {delta_y:+.1}");
                }

                let mut st = self.state.borrow_mut();
                // The wheel takes over cleanly from any touch mode.
                if !matches!(st.mode, ScrollMode::WheelGlide) {
                    st.target_y = current_y;
                    st.velocity_y = 0.0;
                }
                st.displayed_y = current_y;
                st.mode = ScrollMode::WheelGlide;
                st.target_y = (st.target_y + delta_y).clamp(min_offset_y, 0.0);
                st.fling_velocity_y = 0.0;
                st.chain_velocity_y = 0.0;
                st.chain_time = None;
                st.last_touch = None;
                st.history.clear();
                let need_start = !st.animating;
                if need_start {
                    st.animating = true;
                    st.last_frame = Some(now);
                }
                drop(st);

                if need_start {
                    self.schedule_frame(window);
                }
            }
            ScrollDelta::Pixels(delta) => {
                let delta_y = f32::from(delta.y);
                cx.stop_propagation();
                if debug_enabled() {
                    eprintln!("[scroll] touch {:?} dy {delta_y:+.2}", event.touch_phase);
                }

                let mut st = self.state.borrow_mut();
                let mut immediate_commit: Option<f32> = None;

                // Grabbing a coasting fling remembers its velocity so a quick
                // same-direction flick chains with it (GTK4-style).
                if matches!(st.mode, ScrollMode::Fling) {
                    st.chain_velocity_y = st.fling_velocity_y;
                    st.chain_time = Some(now);
                }
                st.displayed_y = current_y;

                match event.touch_phase {
                    TouchPhase::Started => {
                        // Two-finger hold / touch-down: immediately halt any
                        // coasting fling or wheel glide.
                        st.mode = ScrollMode::Idle;
                        st.target_y = current_y;
                        st.velocity_y = 0.0;
                        st.fling_velocity_y = 0.0;
                        st.history.clear();
                        st.last_touch = Some(now);
                    }
                    TouchPhase::Moved => {
                        if !matches!(st.mode, ScrollMode::Idle | ScrollMode::TouchWaitLift) {
                            st.mode = ScrollMode::Idle;
                            st.target_y = current_y;
                            st.velocity_y = 0.0;
                            st.fling_velocity_y = 0.0;
                            st.history.clear();
                        }

                        if delta_y.abs() > f32::EPSILON {
                            // Direct 1:1 tracking while fingers are on the pad.
                            let next_y = (current_y + delta_y).clamp(min_offset_y, 0.0);
                            st.target_y = next_y;
                            st.displayed_y = next_y;
                            st.last_touch = Some(now);
                            if (next_y - current_y).abs() > COMMIT_EPS_PX {
                                immediate_commit = Some(next_y);
                            }

                            st.history.push_back((now, delta_y));
                            while let Some((t, _)) = st.history.front() {
                                if now.duration_since(*t).as_secs_f32() > VELOCITY_WINDOW_SECS {
                                    st.history.pop_front();
                                } else {
                                    break;
                                }
                            }
                        } else {
                            st.last_touch = Some(now);
                        }

                        // Only run a lift-timeout watcher on platforms without
                        // native Wayland AxisStop (e.g. X11).
                        if !has_native_axis_stop() {
                            st.mode = ScrollMode::TouchWaitLift;
                        }
                    }
                    TouchPhase::Ended => {
                        st.last_touch = None;
                        let v = Self::release_velocity(&st.history, now);
                        st.history.clear();
                        self.launch_fling(&mut st, v, now);
                    }
                    TouchPhase::Cancelled => {
                        st.mode = ScrollMode::Idle;
                        st.last_touch = None;
                        st.history.clear();
                        st.fling_velocity_y = 0.0;
                        st.chain_velocity_y = 0.0;
                        st.chain_time = None;
                    }
                }

                let need_frame = matches!(
                    st.mode,
                    ScrollMode::Fling | ScrollMode::Overshoot | ScrollMode::TouchWaitLift
                ) || st.overshoot_y.abs() > 1e-3;
                let need_start = !st.animating && need_frame;
                if need_start {
                    st.animating = true;
                    st.last_frame = Some(now);
                }
                drop(st);

                if let Some(next_y) = immediate_commit {
                    self.handle.set_offset(point(offset.x, px(next_y)));
                    window.refresh();
                }

                if need_start {
                    self.schedule_frame(window);
                }
            }
        }
    }

    /// Launch a kinetic fling if `v` is strong enough, applying GTK4-style
    /// chaining boost from a recently grabbed coast velocity.
    fn launch_fling(&self, st: &mut SmoothScrollState, v: f32, now: Instant) {
        let chain_fresh = st
            .chain_time
            .map(|t| now.duration_since(t).as_secs_f32() <= FLING_CHAIN_WINDOW_SECS)
            .unwrap_or(false);
        let chain_v = if chain_fresh { st.chain_velocity_y } else { 0.0 };
        st.chain_velocity_y = 0.0;
        st.chain_time = None;

        if v.abs() >= FLING_MIN_LAUNCH_VELOCITY {
            let mut v0 = v.clamp(-FLING_MAX_VELOCITY, FLING_MAX_VELOCITY);
            if chain_v * v0 > 0.0 && v0.abs() >= chain_v.abs() * 0.30 {
                v0 = (v0 + FLING_CHAIN_BOOST * chain_v)
                    .clamp(-FLING_MAX_VELOCITY, FLING_MAX_VELOCITY);
                if debug_enabled() {
                    eprintln!("[scroll] fling chain boost → v {v0:+.0}");
                }
            }
            st.mode = ScrollMode::Fling;
            st.fling_velocity_y = v0;
            st.velocity_y = v0;
            if debug_enabled() {
                eprintln!("[scroll] fling launch v {v0:+.0}");
            }
        } else {
            st.mode = ScrollMode::Idle;
            st.fling_velocity_y = 0.0;
            st.velocity_y = 0.0;
        }
    }

    fn schedule_frame(&self, window: &mut Window) {
        let controller = self.clone();
        window.on_next_frame(move |window, _cx| {
            controller.step(window);
        });
    }

    fn step(&self, window: &mut Window) {
        let now = Instant::now();
        let max_y = f32::from(self.handle.max_offset().y).max(0.0);
        let min_offset_y = -max_y;
        let offset = self.handle.offset();
        let current_y = f32::from(offset.y);

        let mut st = self.state.borrow_mut();
        let dt = st
            .last_frame
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.0005, 0.05))
            .unwrap_or(1.0 / 165.0);
        st.last_frame = Some(now);

        if debug_enabled() {
            st.debug_frames += 1;
            st.debug_dt_sum += dt;
            st.debug_dt_max = st.debug_dt_max.max(dt);
            let due = st
                .debug_last_report
                .map(|t| now.duration_since(t).as_secs_f32() >= 0.5)
                .unwrap_or(true);
            if due {
                let n = st.debug_frames.max(1);
                eprintln!(
                    "[scroll] {:>3}f/0.5s mean {:.2}ms max {:.2}ms | {:?} y {:.1} v {:+.0} target {:.1}",
                    st.debug_frames,
                    st.debug_dt_sum * 1000.0 / n as f32,
                    st.debug_dt_max * 1000.0,
                    st.mode,
                    st.displayed_y,
                    st.velocity_y,
                    st.target_y,
                );
                st.debug_frames = 0;
                st.debug_dt_sum = 0.0;
                st.debug_dt_max = 0.0;
                st.debug_last_report = Some(now);
            }
        }

        let mut keep_going = false;
        let mut translation_changed = false;

        match st.mode {
            ScrollMode::Idle => {}

            ScrollMode::WheelGlide => {
                // Exponential approach toward the notch target — crisp and
                // mechanical, with just enough glide to read as smooth.
                let factor = 1.0 - (-WHEEL_RATE * dt).exp();
                let move_y = (st.target_y - st.displayed_y) * factor;
                st.displayed_y += move_y;
                st.velocity_y = if dt > 1e-4 { move_y / dt } else { 0.0 };

                let settled = (st.target_y - st.displayed_y).abs() < SETTLE_EPS_PX
                    && st.velocity_y.abs() < SETTLE_VELOCITY;
                if settled {
                    st.displayed_y = st.target_y;
                    st.velocity_y = 0.0;
                    st.mode = ScrollMode::Idle;
                } else {
                    keep_going = true;
                }
            }

            ScrollMode::TouchWaitLift => {
                // Fallback for non-Wayland backends without AxisStop.
                if let Some(last) = st.last_touch {
                    if now.duration_since(last).as_secs_f32() >= FALLBACK_LIFT_SECS {
                        st.last_touch = None;
                        let v = Self::release_velocity(&st.history, last);
                        st.history.clear();
                        self.launch_fling(&mut st, v, now);
                        keep_going = matches!(st.mode, ScrollMode::Fling);
                    } else {
                        keep_going = true;
                    }
                } else {
                    st.mode = ScrollMode::Idle;
                }
            }

            ScrollMode::Fling => {
                // Exact analytical integral of v0 * exp(-k * t) over [0, dt]:
                // dx = v0 * (1 - exp(-k * dt)) / k — 100% frame-rate independent.
                let v = st.fling_velocity_y;
                let decay = (-FLING_FRICTION * dt).exp();
                let dx = v * (1.0 - decay) / FLING_FRICTION;
                st.displayed_y += dx;
                st.fling_velocity_y = v * decay;
                st.velocity_y = st.fling_velocity_y;
                let clamped = st.displayed_y.clamp(min_offset_y, 0.0);

                if clamped != st.displayed_y {
                    // Hit a page edge mid-fling.
                    st.displayed_y = clamped;
                    if v.abs() >= OVERSHOOT_ENTRY_VELOCITY {
                        st.overshoot_y = 0.0;
                        st.overshoot_velocity_y = v
                            .clamp(-OVERSHOOT_ENTRY_VELOCITY_CAP, OVERSHOOT_ENTRY_VELOCITY_CAP);
                        st.mode = ScrollMode::Overshoot;
                        keep_going = true;
                        if debug_enabled() {
                            eprintln!("[scroll] overshoot entry v {v:+.0}");
                        }
                    } else {
                        st.fling_velocity_y = 0.0;
                        st.velocity_y = 0.0;
                        st.mode = ScrollMode::Idle;
                    }
                } else if st.fling_velocity_y.abs() < FLING_STOP_VELOCITY {
                    st.fling_velocity_y = 0.0;
                    st.velocity_y = 0.0;
                    st.mode = ScrollMode::Idle;
                } else {
                    keep_going = true;
                }
            }

            ScrollMode::Overshoot => {
                // Critically damped spring back to the bound (GTK4:
                // y'' = −20·y' − 100·y in translation space).
                let accel = OVERSHOOT_OMEGA
                    * OVERSHOOT_OMEGA
                    * (0.0 - st.overshoot_y)
                    - 2.0 * OVERSHOOT_OMEGA * st.overshoot_velocity_y;
                st.overshoot_velocity_y += accel * dt;
                st.overshoot_y += st.overshoot_velocity_y * dt;
                if st.overshoot_y.abs() > OVERSHOOT_MAX_PX {
                    st.overshoot_y =
                        st.overshoot_y.clamp(-OVERSHOOT_MAX_PX, OVERSHOOT_MAX_PX);
                    st.overshoot_velocity_y = 0.0;
                }
                translation_changed = true;
                if st.overshoot_y.abs() < 0.5 && st.overshoot_velocity_y.abs() < 10.0 {
                    st.overshoot_y = 0.0;
                    st.overshoot_velocity_y = 0.0;
                    st.mode = ScrollMode::Idle;
                } else {
                    keep_going = true;
                }
            }
        }

        // A canceled (grabbed) rubber band retracts quickly while any other
        // mode runs.
        if !matches!(st.mode, ScrollMode::Overshoot) && st.overshoot_y.abs() > 1e-3 {
            let factor = 1.0 - (-OVERSHOOT_CANCEL_RATE * dt).exp();
            st.overshoot_y *= 1.0 - factor;
            if st.overshoot_y.abs() < 0.5 {
                st.overshoot_y = 0.0;
            }
            translation_changed = true;
            keep_going = true;
        }

        // Commit the display offset to the handle.
        if (st.displayed_y - current_y).abs() > COMMIT_EPS_PX {
            self.handle
                .set_offset(point(offset.x, px(st.displayed_y)));
            window.refresh();
        }
        if translation_changed {
            window.refresh();
        }

        if !keep_going {
            st.animating = false;
            st.last_frame = None;
            st.debug_frames = 0;
            st.debug_dt_sum = 0.0;
            st.debug_dt_max = 0.0;
            st.debug_last_report = None;
        }
        drop(st);

        if keep_going {
            self.schedule_frame(window);
        }
    }
}

/// True when running under Wayland, where our patched `gpui-pre-linux` emits
/// real `TouchPhase::Ended` events from `wl_pointer::Event::AxisStop`.
fn has_native_axis_stop() -> bool {
    static NATIVE: OnceLock<bool> = OnceLock::new();
    *NATIVE.get_or_init(|| std::env::var_os("WAYLAND_DISPLAY").is_some())
}

/// Whether scroll debug logging is enabled (`GIGAMATE_SCROLL_DEBUG=1`).
fn debug_enabled() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| std::env::var("GIGAMATE_SCROLL_DEBUG").is_ok())
}
