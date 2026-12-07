//! Frame-rate-independent smooth scrolling (mouse wheel interpolation +
//! touchpad kinetic inertia) for GPUI scroll containers.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    div, point, prelude::*, px, App, Div, ElementId, ScrollDelta, ScrollEvent, ScrollHandle,
    Stateful, TouchPhase, Window,
};

/// Exponential approach rate for discrete mouse wheel smoothing (1/s).
/// Higher = snappier, lower = floatier. 18.0 reaches ~90% in ~125ms.
const WHEEL_SMOOTH_RATE: f32 = 18.0;

/// Exponential friction rate for touchpad kinetic coasting (1/s).
/// Matches GTK4's `GtkKineticScrolling` feel (~5.0-5.5/s).
const KINETIC_FRICTION: f32 = 5.2;

/// Snap threshold for wheel smoothing (pixels).
const WHEEL_SNAP_EPS: f32 = 0.25;

/// Stop threshold for kinetic coasting (pixels/sec).
const KINETIC_STOP_VELOCITY: f32 = 12.0;

/// Minimum flick velocity to engage kinetic coasting on `TouchPhase::Ended` (pixels/sec).
const KINETIC_MIN_LAUNCH_VELOCITY: f32 = 40.0;

/// Maximum kinetic velocity cap (pixels/sec).
const KINETIC_MAX_VELOCITY: f32 = 6000.0;

/// Inactivity timeout after the last `ScrollDelta::Pixels` event before
/// assuming finger lift-off and launching kinetic coasting (Wayland GPUI
/// hardcodes `TouchPhase::Moved` and never emits `TouchPhase::Ended`).
const TOUCHPAD_LIFT_TIMEOUT_SECS: f32 = 0.035;

#[derive(Clone, Copy, Debug, PartialEq)]
enum ScrollMode {
    Idle,
    Wheel { target_y: f32 },
    TouchpadActive,
    Kinetic { velocity_y: f32 },
}

struct SmoothScrollState {
    mode: ScrollMode,
    animating: bool,
    last_frame: Option<Instant>,
    last_touch_time: Option<Instant>,
    touch_velocity_y: f32,
}

impl Default for SmoothScrollState {
    fn default() -> Self {
        Self {
            mode: ScrollMode::Idle,
            animating: false,
            last_frame: None,
            last_touch_time: None,
            touch_velocity_y: 0.0,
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

    /// Wrap `content` in a vertical scroll viewport that intercepts scroll
    /// events for 165Hz-friendly wheel smoothing and touchpad kinetic inertia.
    pub fn wrap(&self, id: impl Into<ElementId>, content: Div) -> Stateful<Div> {
        let controller = self.clone();
        div()
            .id(id)
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.handle)
            .child(
                content
                    .min_h_full()
                    .on_scroll(move |event: &ScrollEvent, window: &mut Window, cx: &mut App| {
                        controller.on_scroll(event, window, cx);
                    }),
            )
    }

    fn on_scroll(&self, event: &ScrollEvent, window: &mut Window, cx: &mut App) {
        let max_y = f32::from(self.handle.max_offset().y).max(0.0);
        let min_offset_y = -max_y;
        let offset = self.handle.offset();
        let current_y = f32::from(offset.y);

        match event.delta {
            ScrollDelta::Lines(_) => {
                let delta_y = f32::from(event.delta.pixel_delta(window.line_height()).y);
                if delta_y.abs() < f32::EPSILON {
                    return;
                }
                cx.stop_propagation();

                let mut st = self.state.borrow_mut();
                let base_y = match st.mode {
                    ScrollMode::Wheel { target_y } => target_y,
                    _ => current_y,
                };
                let target_y = (base_y + delta_y).clamp(min_offset_y, 0.0);
                st.mode = ScrollMode::Wheel { target_y };
                st.last_touch_time = None;
                st.touch_velocity_y = 0.0;
                let need_start = !st.animating;
                if need_start {
                    st.animating = true;
                    st.last_frame = Some(Instant::now());
                }
                drop(st);

                if need_start {
                    self.schedule_frame(window);
                }
            }
            ScrollDelta::Pixels(delta) => {
                let delta_y = f32::from(delta.y);
                cx.stop_propagation();

                let now = Instant::now();
                let mut st = self.state.borrow_mut();
                match event.touch_phase {
                    TouchPhase::Started => {
                        st.mode = ScrollMode::Idle;
                        st.last_touch_time = Some(now);
                        st.touch_velocity_y = 0.0;
                    }
                    TouchPhase::Moved => {
                        st.mode = ScrollMode::TouchpadActive;
                        if delta_y.abs() > f32::EPSILON {
                            let new_y = (current_y + delta_y).clamp(min_offset_y, 0.0);
                            if (new_y - current_y).abs() > f32::EPSILON {
                                self.handle.set_offset(point(offset.x, px(new_y)));
                                window.refresh();
                            }
                            if let Some(prev) = st.last_touch_time {
                                let dt = now.duration_since(prev).as_secs_f32();
                                if dt > 0.001 && dt < 0.1 {
                                    let inst_v = delta_y / dt;
                                    st.touch_velocity_y =
                                        st.touch_velocity_y * 0.35 + inst_v * 0.65;
                                } else if dt >= 0.1 {
                                    st.touch_velocity_y = 0.0;
                                }
                            }
                            st.last_touch_time = Some(now);
                        }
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
                    TouchPhase::Ended => {
                        let recent = st
                            .last_touch_time
                            .map(|t| now.duration_since(t).as_secs_f32() < 0.06)
                            .unwrap_or(false);
                        let v = st.touch_velocity_y;
                        st.last_touch_time = None;
                        st.touch_velocity_y = 0.0;

                        if recent && v.abs() > KINETIC_MIN_LAUNCH_VELOCITY {
                            st.mode = ScrollMode::Kinetic {
                                velocity_y: v.clamp(-KINETIC_MAX_VELOCITY, KINETIC_MAX_VELOCITY),
                            };
                            let need_start = !st.animating;
                            if need_start {
                                st.animating = true;
                                st.last_frame = Some(now);
                            }
                            drop(st);
                            if need_start {
                                self.schedule_frame(window);
                            }
                        } else {
                            st.mode = ScrollMode::Idle;
                        }
                    }
                    TouchPhase::Cancelled => {
                        st.mode = ScrollMode::Idle;
                        st.last_touch_time = None;
                        st.touch_velocity_y = 0.0;
                    }
                }
            }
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

        let mut keep_going = false;

        match st.mode {
            ScrollMode::Idle => {}
            ScrollMode::Wheel { target_y } => {
                let target_y = target_y.clamp(min_offset_y, 0.0);
                let diff = target_y - current_y;
                if diff.abs() <= WHEEL_SNAP_EPS {
                    if diff.abs() > f32::EPSILON {
                        self.handle.set_offset(point(offset.x, px(target_y)));
                        window.refresh();
                    }
                    st.mode = ScrollMode::Idle;
                } else {
                    let factor = 1.0 - (-WHEEL_SMOOTH_RATE * dt).exp();
                    let next_y = (current_y + diff * factor).clamp(min_offset_y, 0.0);
                    self.handle.set_offset(point(offset.x, px(next_y)));
                    window.refresh();
                    st.mode = ScrollMode::Wheel { target_y };
                    keep_going = true;
                }
            }
            ScrollMode::TouchpadActive => {
                let elapsed = st
                    .last_touch_time
                    .map(|t| now.duration_since(t).as_secs_f32())
                    .unwrap_or(TOUCHPAD_LIFT_TIMEOUT_SECS);
                if elapsed >= TOUCHPAD_LIFT_TIMEOUT_SECS {
                    let v = st.touch_velocity_y;
                    st.last_touch_time = None;
                    st.touch_velocity_y = 0.0;
                    if v.abs() > KINETIC_MIN_LAUNCH_VELOCITY {
                        st.mode = ScrollMode::Kinetic {
                            velocity_y: v.clamp(-KINETIC_MAX_VELOCITY, KINETIC_MAX_VELOCITY),
                        };
                        keep_going = true;
                    } else {
                        st.mode = ScrollMode::Idle;
                    }
                } else {
                    keep_going = true;
                }
            }
            ScrollMode::Kinetic { velocity_y } => {
                let next_v = velocity_y * (-KINETIC_FRICTION * dt).exp();
                let next_y = (current_y + velocity_y * dt).clamp(min_offset_y, 0.0);
                let hit_bound = (next_y <= min_offset_y && velocity_y < 0.0)
                    || (next_y >= 0.0 && velocity_y > 0.0);

                if (next_y - current_y).abs() > f32::EPSILON {
                    self.handle.set_offset(point(offset.x, px(next_y)));
                    window.refresh();
                }

                if hit_bound || next_v.abs() < KINETIC_STOP_VELOCITY {
                    st.mode = ScrollMode::Idle;
                } else {
                    st.mode = ScrollMode::Kinetic { velocity_y: next_v };
                    keep_going = true;
                }
            }
        }

        if !keep_going {
            st.animating = false;
            st.last_frame = None;
        }
        drop(st);

        if keep_going {
            self.schedule_frame(window);
        }
    }
}
