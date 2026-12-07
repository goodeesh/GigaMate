//! Frame-rate-independent smooth scrolling for GPUI scroll containers.
//!
//! Modeled on the scroll stacks of GTK4 (`GtkKineticScrolling`) and Chromium
//! (`ScrollOffsetAnimationCurve`):
//!
//! * **Mouse wheel** — exponential glide toward the accumulated target
//!   (rate 18/s, ~90% of each notch in ~125ms): crisp and mechanical, the
//!   way a wheel should feel. A slower critically damped spring
//!   (τ ≈ 143ms) with velocity chaining read as touch-inertia and was
//!   dropped.
//! * **Touchpad, fingers down** — frame-clock servo follow: input deltas
//!   integrate into a target, and the shown offset approaches it every
//!   display frame (τ ≈ 50ms + velocity feedforward). Motion stays even at
//!   165Hz even though libinput emits at ~120Hz, which removes the
//!   event/frame-rate beat pattern of direct 1:1 application.
//! * **Touchpad lift** — kinetic fling with GTK4's exponential deceleration
//!   (`y'' = −4·y'`, τ = 250ms), launched from a 150ms recency window, with
//!   GTK-style velocity chaining for consecutive flicks in the same
//!   direction.
//! * **Page edges** — flings stop dead at page edges (the optional GTK4-style
//!   rubber-band overshoot — 100px, critically damped — is implemented but
//!   disabled via [`OVERSHOOT_ENTRY_VELOCITY`]; GPUI clamps scroll offsets
//!   during prepaint, so when enabled it is painted by translating a
//!   clip-window wrapper around the GPUI viewport instead of moving the
//!   scroll offset itself).
//!
//! Wayland note: `gpui-pre-linux` hardcodes `TouchPhase::Moved` and never
//! emits `TouchPhase::Ended`, so finger lift-off is detected by a short input
//! silence ([`TOUCH_LIFT_SECS`]). Phases are honored where the platform
//! delivers them.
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

/// Wheel glide: exponential approach rate (1/s), matching the v1 tuning the
/// user approved — ~90% of a notch in ~125ms. Snappy and mechanical; a
/// slower critically damped spring (τ ≈ 143ms, Zed/Chromium-style) read as
/// touch-inertia and was dropped.
const WHEEL_RATE: f32 = 18.0;

/// Touch servo: first-order follow rate (1/s). τ ≈ 50ms; even motion every
/// display frame while filtering the ~120Hz input / 165Hz frame beat pattern.
const TOUCH_FOLLOW_RATE: f32 = 20.0;

/// Touch servo feedforward horizon (s) = 1 / [`TOUCH_FOLLOW_RATE`]: cancels
/// the first-order lag while the finger moves at constant speed. Capped so a
/// stale velocity after the finger plants creeps at most a few px.
const TOUCH_FEEDFORWARD_SECS: f32 = 1.0 / TOUCH_FOLLOW_RATE;
const FEEDFORWARD_MAX_PX: f32 = 32.0;

/// Fling deceleration `m` in `y'' = −m·y'` — GTK4's `DECELERATION_FRICTION`
/// (4), a 250ms glide tail. Browsers coast even longer (~325ms).
const FLING_FRICTION: f32 = 4.0;

/// Fling stops when velocity decays below this (px/s).
const FLING_STOP_VELOCITY: f32 = 30.0;

/// Minimum flick velocity to launch a fling (px/s).
const FLING_MIN_LAUNCH_VELOCITY: f32 = 40.0;

/// Fling velocity cap (px/s).
const FLING_MAX_VELOCITY: f32 = 6000.0;

/// Consecutive-flick chaining: fraction of the remembered coast velocity
/// added to a same-direction flick (GTK4-style velocity accumulation).
const FLING_CHAIN_BOOST: f32 = 0.35;

/// Velocity estimation window for the fling (s) — GTK4/~browser standard.
const VELOCITY_WINDOW_SECS: f32 = 0.150;

/// Input silence that means finger lift-off on Wayland (s). Typical touchpad
/// event interval is ~8ms at 120Hz, so 35ms is four missed events.
const TOUCH_LIFT_SECS: f32 = 0.035;

/// Rubber-band overshoot: max travel (px) and critically damped spring rate
/// (rad/s). GTK4: `MAX_OVERSHOOT_DISTANCE 100`, `OVERSHOOT_FRICTION 20 / 2`.
const OVERSHOOT_MAX_PX: f32 = 100.0;
const OVERSHOOT_OMEGA: f32 = 10.0;

/// Fling hitting a bound bounces only if still faster than this (px/s);
/// otherwise it stops dead at the edge. `f32::INFINITY` disables the
/// rubber-band entirely — set back to ~300.0 (GTK4's feel) to re-enable.
const OVERSHOOT_ENTRY_VELOCITY: f32 = f32::INFINITY;

/// Rubber-band spring entry velocity cap (px/s) so a violent fling does not
/// slam the band to its limit.
const OVERSHOOT_ENTRY_VELOCITY_CAP: f32 = 3000.0;

/// How fast a canceled (grabbed) rubber band retracts (1/s).
const OVERSHOOT_CANCEL_RATE: f32 = 20.0;

/// Glide settle thresholds: within ε px of target and below this velocity.
const SETTLE_EPS_PX: f32 = 0.25;
const SETTLE_VELOCITY: f32 = 20.0;

/// Commit threshold: don't touch the handle for sub-pixel differences (px).
const COMMIT_EPS_PX: f32 = 0.05;

// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum ScrollMode {
    Idle,
    /// Servo-follow of an input-driven target (wheel or fingers down).
    Glide,
    /// Kinetic coast after finger lift.
    Fling,
    /// Rubber-band spring back past a bound.
    Overshoot,
}

struct SmoothScrollState {
    mode: ScrollMode,
    animating: bool,
    /// True while a Glide is driven by the mouse wheel (spring profile);
    /// false = touchpad servo profile.
    glide_wheel: bool,
    /// Input target: integral of all deltas, clamped to bounds.
    target_y: f32,
    /// Offset we last committed to the handle.
    displayed_y: f32,
    /// Display velocity (px/s), kept for continuity between modes.
    velocity_y: f32,
    /// Smoothed touch input stream velocity (px/s), for servo feedforward.
    input_velocity_y: f32,
    /// Current fling velocity (px/s, down = negative).
    fling_velocity_y: f32,
    /// Coast velocity remembered when a fling is grabbed, for chaining.
    chain_velocity_y: f32,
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
            glide_wheel: false,
            target_y: 0.0,
            displayed_y: 0.0,
            velocity_y: 0.0,
            input_velocity_y: 0.0,
            fling_velocity_y: 0.0,
            chain_velocity_y: 0.0,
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
    /// touchpad servo follow, kinetic fling and rubber-band overshoot.
    ///
    /// GPUI clamps scroll offsets to content bounds during prepaint, so the
    /// rubber-band is painted by translating an `overflow_hidden` clip
    /// window around the (still GPUI-managed) scroll viewport:
    ///
    /// ```text
    /// clip window (relative, overflow_hidden, flex_1)
    /// └─ translated pane (absolute, top = ±overshoot, size_full)
    ///    └─ GPUI scroll viewport (id, overflow_y_scroll, track_scroll)
    ///      └─ content (on_scroll intercepted, stop_propagation)
    /// ```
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

    /// Window-average flick velocity over the recent history (px/s).
    fn window_velocity(history: &VecDeque<(Instant, f32)>, fallback: f32) -> f32 {
        if history.len() < 2 {
            return fallback;
        }
        let mut sum = 0.0;
        for &(_, delta) in history.iter() {
            sum += delta;
        }
        let newest = history.back().map(|(t, _)| *t).unwrap();
        let oldest = history.front().map(|(t, _)| *t).unwrap();
        let span = newest.duration_since(oldest).as_secs_f32();
        if span >= 0.01 {
            sum / span
        } else {
            fallback
        }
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
                if !matches!(st.mode, ScrollMode::Glide) || !st.glide_wheel {
                    st.target_y = current_y;
                    st.velocity_y = 0.0;
                }
                st.displayed_y = current_y;
                st.mode = ScrollMode::Glide;
                st.glide_wheel = true;
                st.target_y = (st.target_y + delta_y).clamp(min_offset_y, 0.0);
                st.fling_velocity_y = 0.0;
                st.input_velocity_y = 0.0;
                st.chain_velocity_y = 0.0;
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
                // Grabbing a coasting fling remembers its velocity so a quick
                // same-direction flick chains with it (GTK4-style).
                if matches!(st.mode, ScrollMode::Fling) {
                    st.chain_velocity_y = st.fling_velocity_y;
                }
                st.displayed_y = current_y;

                match event.touch_phase {
                    TouchPhase::Started => {
                        st.mode = ScrollMode::Glide;
                        st.glide_wheel = false;
                        st.target_y = current_y;
                        st.velocity_y = 0.0;
                        st.input_velocity_y = 0.0;
                        st.fling_velocity_y = 0.0;
                        st.history.clear();
                        st.last_touch = Some(now);
                    }
                    TouchPhase::Moved => {
                        // Take over from wheel/fling/overshoot into the touch servo.
                        if st.glide_wheel || !matches!(st.mode, ScrollMode::Glide) {
                            st.mode = ScrollMode::Glide;
                            st.glide_wheel = false;
                            st.target_y = current_y;
                            st.velocity_y = 0.0;
                            st.fling_velocity_y = 0.0;
                        }
                        if delta_y.abs() > f32::EPSILON {
                            st.target_y = (st.target_y + delta_y).clamp(min_offset_y, 0.0);
                            let prev = st.last_touch;
                            st.last_touch = Some(now);
                            if let Some(prev) = prev {
                                let dt = now.duration_since(prev).as_secs_f32();
                                if dt > 0.001 && dt < 0.1 {
                                    let instantaneous = delta_y / dt;
                                    st.input_velocity_y = st.input_velocity_y * 0.3
                                        + instantaneous * 0.7;
                                }
                            }
                            st.history.push_back((now, delta_y));
                            while let Some((t, _)) = st.history.front() {
                                if now.duration_since(*t).as_secs_f32()
                                    > VELOCITY_WINDOW_SECS
                                {
                                    st.history.pop_front();
                                } else {
                                    break;
                                }
                            }
                        } else {
                            // A zero-delta tick still counts as finger-down.
                            st.last_touch = Some(now);
                        }
                    }
                    TouchPhase::Ended => {
                        st.last_touch = None;
                        let v = Self::window_velocity(&st.history, st.input_velocity_y);
                        st.history.clear();
                        st.input_velocity_y = 0.0;
                        self.launch_fling(&mut st, v);
                    }
                    TouchPhase::Cancelled => {
                        st.mode = ScrollMode::Idle;
                        st.last_touch = None;
                        st.history.clear();
                        st.input_velocity_y = 0.0;
                        st.fling_velocity_y = 0.0;
                        st.chain_velocity_y = 0.0;
                    }
                }

                let need_start = !st.animating
                    && matches!(st.mode, ScrollMode::Glide | ScrollMode::Fling);
                if need_start {
                    st.animating = true;
                    st.last_frame = Some(now);
                }
                drop(st);

                if need_start {
                    self.schedule_frame(window);
                }
            }
        }
    }

    /// Launch a fling (if `v` is strong enough), applying the GTK-style
    /// chaining boost from a remembered coast velocity. A weak velocity keeps
    /// the servo running so it settles onto the target before going idle.
    fn launch_fling(&self, st: &mut SmoothScrollState, v: f32) {
        if v.abs() > FLING_MIN_LAUNCH_VELOCITY {
            let mut v0 = v.clamp(-FLING_MAX_VELOCITY, FLING_MAX_VELOCITY);
            if st.chain_velocity_y * v0 > 0.0
                && v0.abs() >= st.chain_velocity_y.abs() * 0.33
            {
                v0 = (v0 + FLING_CHAIN_BOOST * st.chain_velocity_y)
                    .clamp(-FLING_MAX_VELOCITY, FLING_MAX_VELOCITY);
                if debug_enabled() {
                    eprintln!("[scroll] fling chain boost → v {v0:+.0}");
                }
            }
            st.chain_velocity_y = 0.0;
            st.mode = ScrollMode::Fling;
            st.fling_velocity_y = v0;
            if debug_enabled() {
                eprintln!("[scroll] fling launch v {v0:+.0}");
            }
        } else {
            st.chain_velocity_y = 0.0;
            st.mode = ScrollMode::Glide;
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

            ScrollMode::Glide => {
                // Finger lift detection (Wayland never sends Ended).
                if !st.glide_wheel {
                    if let Some(last) = st.last_touch {
                        if now.duration_since(last).as_secs_f32() >= TOUCH_LIFT_SECS {
                            st.last_touch = None;
                            let v =
                                Self::window_velocity(&st.history, st.input_velocity_y);
                            st.history.clear();
                            st.input_velocity_y = 0.0;
                            self.launch_fling(&mut st, v);
                        }
                    }
                }

                if matches!(st.mode, ScrollMode::Glide) {
                    if st.glide_wheel {
                        // Exponential approach toward the notch target —
                        // crisp and mechanical, with just enough glide to
                        // read as smooth at 165Hz.
                        let factor = 1.0 - (-WHEEL_RATE * dt).exp();
                        let move_y = (st.target_y - st.displayed_y) * factor;
                        st.displayed_y += move_y;
                        st.velocity_y = if dt > 1e-4 { move_y / dt } else { 0.0 };
                    } else {
                        // First-order servo toward a velocity-predicted
                        // target: even per-frame motion at display rate
                        // regardless of input event cadence.
                        let feedforward = (st.input_velocity_y * TOUCH_FEEDFORWARD_SECS)
                            .clamp(-FEEDFORWARD_MAX_PX, FEEDFORWARD_MAX_PX);
                        let predicted =
                            (st.target_y + feedforward).clamp(min_offset_y, 0.0);
                        let factor = 1.0 - (-TOUCH_FOLLOW_RATE * dt).exp();
                        let move_y = (predicted - st.displayed_y) * factor;
                        st.displayed_y += move_y;
                        st.velocity_y = if dt > 1e-4 { move_y / dt } else { 0.0 };
                    }

                    let settled = (st.target_y - st.displayed_y).abs() < SETTLE_EPS_PX
                        && st.velocity_y.abs() < SETTLE_VELOCITY
                        && (st.glide_wheel || st.last_touch.is_none());
                    if settled {
                        st.displayed_y = st.target_y;
                        st.velocity_y = 0.0;
                        st.chain_velocity_y = 0.0;
                        st.mode = ScrollMode::Idle;
                    } else {
                        keep_going = true;
                    }
                } else {
                    // A fling launched this frame; keep the loop alive.
                    keep_going = true;
                }
            }

            ScrollMode::Fling => {
                let v = st.fling_velocity_y;
                st.displayed_y += v * dt;
                st.fling_velocity_y = v * (-FLING_FRICTION * dt).exp();
                let clamped = st.displayed_y.clamp(min_offset_y, 0.0);

                if clamped != st.displayed_y {
                    // Hit a page edge mid-fling.
                    st.displayed_y = clamped;
                    if v.abs() >= OVERSHOOT_ENTRY_VELOCITY {
                        st.overshoot_y = 0.0;
                        st.overshoot_velocity_y = v
                            .clamp(-OVERSHOOT_ENTRY_VELOCITY_CAP, OVERSHOOT_ENTRY_VELOCITY_CAP);
                        st.mode = ScrollMode::Overshoot;
                        if debug_enabled() {
                            eprintln!("[scroll] overshoot entry v {v:+.0}");
                        }
                    } else {
                        st.chain_velocity_y = 0.0;
                        st.mode = ScrollMode::Idle;
                    }
                } else if st.fling_velocity_y.abs() < FLING_STOP_VELOCITY {
                    st.chain_velocity_y = 0.0;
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

/// Whether scroll debug logging is enabled (`GIGAMATE_SCROLL_DEBUG=1`).
fn debug_enabled() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| std::env::var("GIGAMATE_SCROLL_DEBUG").is_ok())
}
