//! Dedicated dGPU power-session window (`gigamate-center --dgpu-power-window`).
//!
//! The window is a pure view of `gpu.power.view`. It never computes process
//! targets and never quits while a rail operation is running.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gigamate_common::json::JsonValue;
use gigamate_common::world;
use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, FontWeight, Window, WindowAppearance,
    WindowBounds, WindowControlArea, WindowDecorations, WindowOptions,
};

use crate::assets;
use crate::ipc;
use crate::theme::{self, ThemeTokens, Tone};
use crate::ui::{self, ButtonVariant};

struct WindowGuard {
    _lock: std::fs::File,
    _listener: UnixListener,
    socket: PathBuf,
    show_rx: Receiver<()>,
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn acquire_window() -> Option<WindowGuard> {
    let socket = world::dgpu_window_socket_path();
    if let Ok(mut stream) = UnixStream::connect(&socket) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.write_all(b"SHOW\n");
        return None;
    }
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::create_dir_all(socket.parent().unwrap_or_else(|| std::path::Path::new("/tmp")));
    let listener = UnixListener::bind(&socket).ok()?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(world::dgpu_window_lock_path())
        .ok()?;
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    use std::os::unix::io::AsRawFd;
    if unsafe { flock(lock.as_raw_fd(), 2 | 4) } != 0 {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    let accept = listener.try_clone().ok()?;
    std::thread::Builder::new()
        .name("gigamate-dgpu-window-show".into())
        .spawn(move || {
            for stream in accept.incoming() {
                let Ok(s) = stream else { break };
                let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                for line in BufReader::new(s).lines().take(1).flatten() {
                    if line.trim().eq_ignore_ascii_case("SHOW") {
                        let _ = tx.send(());
                    }
                }
            }
        })
        .ok()?;
    Some(WindowGuard {
        _lock: lock,
        _listener: listener,
        socket,
        show_rx: rx,
    })
}

fn s<'a>(v: &'a JsonValue, key: &str) -> &'a str {
    v.get_str(key).unwrap_or("")
}

fn arr_strings(v: Option<&JsonValue>) -> Vec<String> {
    let Some(JsonValue::Array(items)) = v else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|x| match x {
            JsonValue::Str(s) => Some(s.clone()),
            _ => x.get_str("source").or_else(|| x.get_str("name")).map(str::to_string),
        })
        .collect()
}

fn state_of(view: &JsonValue) -> (&str, bool) {
    let session = view.get("session").filter(|v| !matches!(v, JsonValue::Null));
    match session {
        Some(sess) => {
            let state = s(sess, "state");
            let active = state == "prompt" || state == "running";
            (state, active)
        }
        None => ("idle", false),
    }
}

pub struct PowerWindowApp {
    guard: WindowGuard,
    dark: bool,
    kit_dark: Option<(bool, Option<u32>)>,
    window_appearance: WindowAppearance,
    view: Option<JsonValue>,
    loading: bool,
    stale: bool,
    error_streak: u32,
    last_ok: Option<Instant>,
    expanded: HashSet<String>,
    busy: bool,
    action_error: Option<String>,
    running: Arc<AtomicBool>,
}

impl PowerWindowApp {
    fn new(guard: WindowGuard, running: Arc<AtomicBool>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance = window.appearance();
        let dark = !matches!(
            appearance,
            WindowAppearance::Light | WindowAppearance::VibrantLight
        );
        let mut kit_dark = None;
        theme::sync_gpui_component_theme(dark, None, &mut kit_dark, cx);
        cx.observe_window_appearance(window, |this, window, cx| {
            this.window_appearance = window.appearance();
            this.sync_theme(cx);
            cx.notify();
        })
        .detach();
        let app = Self {
            guard,
            dark,
            kit_dark,
            window_appearance: appearance,
            view: None,
            loading: true,
            stale: false,
            error_streak: 0,
            last_ok: None,
            expanded: HashSet::new(),
            busy: false,
            action_error: None,
            running,
        };
        Self::start_polling(cx);
        app
    }

    fn sync_theme(&mut self, cx: &mut Context<Self>) {
        let want_dark = !matches!(
            self.window_appearance,
            WindowAppearance::Light | WindowAppearance::VibrantLight
        );
        self.dark = want_dark;
        theme::sync_gpui_component_theme(want_dark, None, &mut self.kit_dark, cx);
    }

    fn start_polling(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let (delay, mut show) = match this.read_with(cx, |this, _| {
                    let active = this
                        .view
                        .as_ref()
                        .map(|v| state_of(v).1)
                        .unwrap_or(true);
                    let mut show = false;
                    while this.guard.show_rx.try_recv().is_ok() {
                        show = true;
                    }
                    let delay = if this.view.is_none() {
                        0
                    } else if this.error_streak > 0 {
                        2000
                    } else if active {
                        300
                    } else {
                        1000
                    };
                    (delay, show)
                }) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
                let out = cx
                    .background_executor()
                    .spawn(async move { ipc::power_view() })
                    .await;
                let alive = this
                    .update(cx, |this, cx| {
                        while this.guard.show_rx.try_recv().is_ok() {
                            show = true;
                        }
                        match out {
                            Ok(v) => {
                                this.view = Some(v);
                                this.loading = false;
                                this.stale = false;
                                this.error_streak = 0;
                                this.last_ok = Some(Instant::now());
                            }
                            Err(_) => {
                                this.loading = false;
                                this.stale = true;
                                this.error_streak = this.error_streak.saturating_add(1);
                            }
                        }
                        let running = this
                            .view
                            .as_ref()
                            .map(|v| state_of(v).0 == "running")
                            .unwrap_or(false);
                        this.running.store(running, Ordering::SeqCst);
                        if show {
                            for handle in cx.windows() {
                                let _ = handle.update(cx, |_, window, _| window.activate_window());
                            }
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    fn run_action<F>(&mut self, quit_on_ok: bool, cx: &mut Context<Self>, f: F)
    where
        F: FnOnce() -> Result<JsonValue, String> + Send + 'static,
    {
        if self.busy {
            return;
        }
        self.busy = true;
        self.action_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_executor()
                .spawn(async move { f() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match out {
                    Ok(_) => {
                        if quit_on_ok {
                            cx.quit();
                        }
                    }
                    Err(e) => this.action_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn session_parts(&self) -> Option<(&JsonValue, String, u64)> {
        let sess = self
            .view
            .as_ref()?
            .get("session")
            .filter(|v| !matches!(v, JsonValue::Null))?;
        let id = s(sess, "id").to_string();
        let rev = sess.get_i64("revision").unwrap_or(0).max(0) as u64;
        Some((sess, id, rev))
    }

    fn render_top_bar(&self, t: &ThemeTokens, running: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl_fg = t.text_secondary;
        div()
            .id("power-top-bar")
            .window_control_area(WindowControlArea::Drag)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(34.0))
            .pl(px(14.0))
            .pr(px(8.0))
            .bg(rgb(t.surface_container_low))
            .border_b_1()
            .border_color(rgb(t.outline_variant))
            .on_mouse_down(gpui::MouseButton::Left, |_ev, window, _cx| {
                window.start_window_move();
            })
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_primary))
                    .child("GigaMate — Discrete GPU Power"),
            )
            .child(
                div()
                    .id("power-win-close")
                    .window_control_area(WindowControlArea::Close)
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(26.0))
                    .h(px(22.0))
                    .rounded(px(6.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(ctrl_fg))
                    .cursor_pointer()
                    .when(!running, |el| {
                        el.hover(|s| s.bg(rgb(0xEF4444)).text_color(rgb(0xFFFFFF)))
                    })
                    .on_click(cx.listener(move |this, _e: &gpui::ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        if this.running.load(Ordering::SeqCst) {
                            return;
                        }
                        let terminal = this.session_parts().and_then(|(sess, sid, rev)| {
                            let state = s(sess, "state").to_string();
                            matches!(state.as_str(), "succeeded" | "failed" | "cancelled")
                                .then_some((sid, rev))
                        });
                        if let Some((sid, rev)) = terminal {
                            this.run_action(true, cx, move || ipc::power_dismiss(&sid, rev));
                        } else {
                            cx.quit();
                        }
                    }))
                    .child("×"),
            )
    }

    fn render_holders(&self, view: &JsonValue, state: &str, t: &ThemeTokens, cx: &mut Context<Self>) -> gpui::Div {
        let holders = view.get("holders");
        let completeness = holders.and_then(|h| h.get_str("completeness")).unwrap_or("unavailable");
        let unattributed = holders.and_then(|h| h.get_bool("unattributed")).unwrap_or(false);
        let missing = arr_strings(holders.and_then(|h| h.get("missing_sources")));
        let apps = holders
            .and_then(|h| h.get_array("apps"))
            .map(|a| a.to_vec())
            .unwrap_or_default();
        let captured_age = holders.and_then(|h| h.get_i64("age_ms")).unwrap_or(0);

        let mut wrap = div().flex().flex_col().gap_2();

        if completeness != "complete" {
            wrap = wrap.child(ui::banner(
                "Holder check incomplete",
                if missing.is_empty() {
                    "Some process information could not be read. This is not the same as no applications using the GPU.".to_string()
                } else {
                    format!("Could not read: {}. Treat the list as incomplete.", missing.join(", "))
                },
                Tone::Warning,
                t,
            ));
        }
        if unattributed {
            wrap = wrap.child(ui::banner(
                "dGPU is still active",
                "No application could be attributed to it. The GPU may be held by a driver/kernel client; it will not be powered off silently.".to_string(),
                Tone::Warning,
                t,
            ));
        }

        let mut list = div()
            .flex()
            .flex_col()
            .gap_1()
            .p(px(10.0))
            .rounded(px(10.0))
            .bg(rgb(t.surface_container_high))
            .border_1()
            .border_color(rgb(t.outline_variant))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child(format!("APPLICATIONS USING THE DISCRETE GPU ({})", apps.len())),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(format!("checked {}s ago", (captured_age / 1000).max(0))),
                    ),
            );

        if apps.is_empty() && completeness == "complete" && !unattributed {
            list = list.child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(t.text_muted))
                    .child("No application is holding the discrete GPU."),
            );
        }

        let closing = arr_strings(
            view.get("session")
                .and_then(|x| x.get("prompt"))
                .and_then(|p| p.get("closing_apps")),
        );

        for (idx, app) in apps.iter().enumerate() {
            let key = s(app, "key").to_string();
            let name = s(app, "name").to_string();
            let unit = app.get_str("unit").unwrap_or("").to_string();
            let app_protected = app.get_bool("protected").unwrap_or(false);
            let closable = app.get_bool("closable").unwrap_or(false);
            let procs = app.get_array("processes").map(|a| a.to_vec()).unwrap_or_default();
            let expanded = self.expanded.contains(&key);
            let is_closing = closing.iter().any(|k| k == &key);
            let prompt = view.get("session").and_then(|x| x.get("prompt"));
            let can_act = state == "prompt"
                && prompt.is_some()
                && !self.busy
                && !self.stale
                && closing.is_empty();

            let mut head = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_primary))
                                        .child(name.clone()),
                                )
                                .when(app_protected, |el| {
                                    el.child(ui::status_pill("Protected", Tone::Warning, t))
                                })
                                .child(
                                    ui::mono()
                                        .text_size(px(10.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(format!("{} process{}", procs.len(), if procs.len() == 1 { "" } else { "es" })),
                                ),
                        )
                        .when(!unit.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(unit.clone()),
                            )
                        }),
                );

            let toggle_key = key.clone();
            head = head.child(
                div()
                    .id(("power-expand", idx as u32))
                    .cursor_pointer()
                    .px(px(6.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .text_size(px(10.5))
                    .text_color(rgb(t.text_secondary))
                    .hover(|s| s.bg(rgb(t.surface_container_low)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded.remove(&toggle_key) {
                            this.expanded.insert(toggle_key.clone());
                        }
                        cx.notify();
                    }))
                    .child(if expanded { "Hide details" } else { "Details" }),
            );

            if closable {
                let id = self.session_parts().map(|x| (x.1, x.2));
                if let Some((sid, rev)) = id {
                    let app_key = key.clone();
                    head = head.child(ui::action_button(
                        ("power-close-app", idx as u32),
                        if is_closing { "Closing…" } else { "Close" },
                        ButtonVariant::Danger,
                        !can_act || is_closing || closing.contains(&key),
                        t,
                        cx.listener(move |this, _, _, cx| {
                            let sid = sid.clone();
                            let key = app_key.clone();
                            this.run_action(false, cx, move || {
                                ipc::power_close_app(&sid, rev, &key)
                            });
                        }),
                    ));
                }
            } else if app_protected {
                head = head.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(rgb(t.text_muted))
                        .child("System process — not closable"),
                );
            }

            let mut card = div()
                .flex()
                .flex_col()
                .gap_1()
                .p(px(8.0))
                .rounded(px(8.0))
                .bg(rgb(t.surface_container))
                .border_1()
                .border_color(rgb(t.outline_variant))
                .child(head);

            if expanded {
                for proc in procs {
                    let pid = proc.get_i64("pid").unwrap_or(0);
                    let start = proc.get_i64("start_ticks").unwrap_or(0);
                    let uid = proc.get_i64("uid").unwrap_or(0);
                    let cmdline = s(&proc, "cmdline");
                    let sources = proc
                        .get_array("sources")
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.get_str("source").or_else(|| v.get_str("name")))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    let protected = proc.get_bool("protected").unwrap_or(false);
                    card = card.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .pl(px(6.0))
                            .border_l_1()
                            .border_color(rgb(t.outline_variant))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(ui::mono().text_size(px(10.5)).text_color(rgb(t.text_secondary)).child(format!("PID {pid} · start {start} · uid {uid}")))
                                    .when(protected, |el| el.child(ui::status_pill("Protected", Tone::Warning, t))),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_secondary))
                                    .child(if cmdline.is_empty() { "(no command line)".to_string() } else { cmdline.to_string() }),
                            )
                            .when(!sources.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(format!("seen via: {sources}")),
                                )
                            }),
                    );
                }
            }
            list = list.child(card);
        }
        wrap = wrap.child(list);
        wrap
    }
}

fn step_tone(status: &str) -> Tone {
    match status {
        "done" => Tone::Success,
        "active" => Tone::Accent,
        "failed" => Tone::Error,
        "skipped" => Tone::Neutral,
        _ => Tone::Neutral,
    }
}

fn step_label(status: &str) -> &'static str {
    match status {
        "done" => "Done",
        "active" => "In progress",
        "failed" => "Failed",
        "skipped" => "Skipped",
        _ => "Waiting",
    }
}

impl Render for PowerWindowApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ThemeTokens::for_mode(self.dark);
        let view = self.view.clone();
        let (state, active) = view.as_ref().map(state_of).unwrap_or(("idle", false));
        let running = state == "running";
        let session = view
            .as_ref()
            .and_then(|v| v.get("session"))
            .filter(|v| !matches!(v, JsonValue::Null));
        let outcome = session.and_then(|s| s.get("outcome")).filter(|v| !matches!(v, JsonValue::Null));
        let op = session.and_then(|s| s.get("operation")).filter(|v| !matches!(v, JsonValue::Null));
        let prompt = session.and_then(|s| s.get("prompt")).filter(|v| !matches!(v, JsonValue::Null));

        let (pill_text, pill_tone) = match state {
            "prompt" => ("Needs confirmation", Tone::Warning),
            "running" => ("In progress", Tone::Accent),
            "succeeded" => ("Powered off", Tone::Success),
            "failed" => ("Failed", Tone::Error),
            "cancelled" => ("Cancelled", Tone::Neutral),
            _ if self.loading => ("Checking…", Tone::Neutral),
            _ => ("Ready", Tone::Neutral),
        };

        let mut body = div()
            .id("power-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .gap_2();

        if self.stale {
            body = body.child(ui::banner(
                "Reconnecting to GigaMate core…",
                "Showing the last known state. Actions are disabled until the connection returns."
                    .to_string(),
                Tone::Warning,
                &t,
            ));
        }
        if let Some(err) = self.action_error.clone() {
            body = body.child(ui::banner("Action failed", err, Tone::Error, &t));
        }

        if let Some(v) = view.as_ref() {
            let displays = arr_strings(v.get("displays"));
            if !displays.is_empty() {
                body = body.child(ui::banner(
                    "External display wired to the dGPU",
                    format!("Disconnect {} before powering off the discrete GPU.", displays.join(", ")),
                    Tone::Error,
                    &t,
                ));
            }
            let blockers = arr_strings(prompt.and_then(|p| p.get("blockers")));
            if blockers.iter().any(|b| b == "protected") {
                body = body.child(ui::banner(
                    "Protected application is using the dGPU",
                    "GigaMate will not close compositor or system processes. Close them manually or keep the dGPU on.".to_string(),
                    Tone::Warning,
                    &t,
                ));
            }
            if blockers.iter().any(|b| b == "unverified") {
                body = body.child(ui::banner(
                    "Usage could not be fully verified",
                    "Some process or driver information was unavailable. The GPU will not be cut silently.".to_string(),
                    Tone::Warning,
                    &t,
                ));
            }
            if blockers.iter().any(|b| b == "unattributed") {
                body = body.child(ui::banner(
                    "dGPU is active without a named application",
                    "A driver or kernel client may still be using it.".to_string(),
                    Tone::Warning,
                    &t,
                ));
            }

            let age = self.last_ok.map(|i| i.elapsed().as_secs()).unwrap_or(0);
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_muted))
                            .child(match state {
                                "prompt" => "Review what is using the discrete GPU before cutting its power rail.",
                                "running" => "GigaMate is completing the power operation. Keep this window open until it finishes.",
                                "succeeded" => "The power operation completed.",
                                "failed" => "The power operation did not complete.",
                                "cancelled" => "The power request was cancelled.",
                                _ => "No dGPU power request is waiting for you.",
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(format!("last checked {age}s ago")),
                    ),
            );

            body = body.child(self.render_holders(v, state, &t, cx));

            if let Some(p) = prompt {
                if let Some(note) = p.get_str("notice").filter(|n| !n.trim().is_empty()) {
                    body = body.child(ui::banner("List changed", note.to_string(), Tone::Info, &t));
                }
            }

            if let Some(op) = op {
                let kind = s(op, "kind");
                let phase = s(op, "phase");
                let ac_online = v.get_bool("ac_online").unwrap_or(false);
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(rgb(t.surface_container_high))
                    .border_1()
                    .border_color(rgb(t.outline_variant))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(if kind == "on" { "Restoring the discrete GPU" } else { "Powering off the discrete GPU" }),
                            )
                            .child(ui::status_pill(phase, Tone::Accent, &t)),
                    );
                if kind == "off" && ac_online {
                    card = card.child(ui::banner(
                        "Charger connected",
                        "The current step will finish, then GigaMate will restore the dGPU.".to_string(),
                        Tone::Info,
                        &t,
                    ));
                }
                if let Some(steps) = op.get_array("steps") {
                    for (i, step) in steps.iter().enumerate() {
                        let st = s(step, "status");
                        let label = s(step, "label");
                        let detail = step.get_str("detail").unwrap_or("");
                        let mut row = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(7.0))
                            .bg(rgb(t.surface_container))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(if st == "pending" || st == "skipped" { rgb(t.text_muted) } else { rgb(t.text_primary) })
                                            .child(format!("{}. {label}", i + 1)),
                                    )
                                    .when(!detail.is_empty(), |el| {
                                        el.child(div().text_size(px(10.5)).text_color(rgb(t.text_muted)).child(detail.to_string()))
                                    }),
                            )
                            .child(ui::status_pill(step_label(st), step_tone(st), &t));
                        card = card.child(row);
                    }
                }
                body = body.child(card);
            }

            if let Some(out) = outcome {
                let kind = s(out, "kind");
                let message = s(out, "message");
                let tone = match kind {
                    "succeeded" => Tone::Success,
                    "failed" => Tone::Error,
                    _ => Tone::Neutral,
                };
                body = body.child(ui::banner(
                    match kind {
                        "succeeded" => "dGPU powered off",
                        "failed" => "Could not complete the power operation",
                        _ => "Request cancelled",
                    },
                    if message.is_empty() {
                        format!("Outcome: {}", s(out, "reason"))
                    } else {
                        message.to_string()
                    },
                    tone,
                    &t,
                ));
            }
        }

        let mut footer = div()
            .flex()
            .flex_row()
            .justify_end()
            .gap_2()
            .pt_2()
            .border_t_1()
            .border_color(rgb(t.outline_variant));

        let stale_or_busy = self.stale || self.busy;
        match state {
            "prompt" => {
                if let Some((_, sid, rev)) = self.session_parts() {
                    let keep_sid = sid.clone();
                    footer = footer.child(ui::action_button(
                        "power-keep-on",
                        "Keep dGPU On",
                        ButtonVariant::Secondary,
                        stale_or_busy,
                        &t,
                        cx.listener(move |this, _, _, cx| {
                            let sid = keep_sid.clone();
                            this.run_action(true, cx, move || ipc::power_keep_on(&sid, rev));
                        }),
                    ));
                    let closable = view
                        .as_ref()
                        .and_then(|v| v.get("holders"))
                        .and_then(|h| h.get_array("apps"))
                        .map(|a| a.iter().filter(|app| app.get_bool("closable").unwrap_or(false)).count())
                        .unwrap_or(0);
                    let can_confirm = prompt.and_then(|p| p.get_bool("can_confirm")).unwrap_or(false);
                    let label = if closable > 0 {
                        format!("Force close {closable} apps & power off")
                    } else {
                        "Power off dGPU".to_string()
                    };
                    let confirm_sid = sid.clone();
                    footer = footer.child(ui::action_button(
                        "power-confirm",
                        label,
                        ButtonVariant::Primary,
                        stale_or_busy || !can_confirm || running,
                        &t,
                        cx.listener(move |this, _, _, cx| {
                            // Close is disabled immediately while confirmation is validated.
                            this.running.store(true, Ordering::SeqCst);
                            let sid = confirm_sid.clone();
                            this.run_action(false, cx, move || ipc::power_confirm(&sid, rev));
                        }),
                    ));
                }
            }
            "running" => {
                footer = footer.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_muted))
                        .child("Power operation in progress — this window cannot be closed until it finishes."),
                );
            }
            "succeeded" => {
                if let Some((_, sid, rev)) = self.session_parts() {
                    footer = footer.child(ui::action_button(
                        "power-done",
                        "Done",
                        ButtonVariant::Primary,
                        stale_or_busy,
                        &t,
                        cx.listener(move |this, _, _, cx| {
                            let sid = sid.clone();
                            this.run_action(true, cx, move || ipc::power_dismiss(&sid, rev));
                        }),
                    ));
                }
            }
            "failed" => {
                let retryable = outcome.and_then(|o| o.get_bool("retryable")).unwrap_or(false);
                if let Some((_, sid, rev)) = self.session_parts() {
                    let close_sid = sid.clone();
                    footer = footer.child(ui::action_button(
                        "power-terminal-close",
                        "Close",
                        ButtonVariant::Secondary,
                        stale_or_busy,
                        &t,
                        cx.listener(move |this, _, _, cx| {
                            let sid = close_sid.clone();
                            this.run_action(true, cx, move || ipc::power_dismiss(&sid, rev));
                        }),
                    ));
                    if retryable {
                        let sid = sid.clone();
                        footer = footer.child(ui::action_button(
                            "power-retry",
                            "Retry",
                            ButtonVariant::Primary,
                            stale_or_busy,
                            &t,
                            cx.listener(move |this, _, _, cx| {
                                let sid = sid.clone();
                                this.run_action(false, cx, move || ipc::power_retry(&sid, rev));
                            }),
                        ));
                    }
                } else {
                    footer = footer.child(ui::action_button(
                        "power-terminal-close2",
                        "Close",
                        ButtonVariant::Secondary,
                        false,
                        &t,
                        cx.listener(|_this, _, _, cx| cx.quit()),
                    ));
                }
            }
            "cancelled" => {
                if let Some((_, sid, rev)) = self.session_parts() {
                    let close_sid = sid.clone();
                    footer = footer.child(ui::action_button(
                        "power-cancel-close",
                        "Close",
                        ButtonVariant::Secondary,
                        stale_or_busy,
                        &t,
                        cx.listener(move |this, _, _, cx| {
                            let sid = close_sid.clone();
                            this.run_action(true, cx, move || ipc::power_dismiss(&sid, rev));
                        }),
                    ));
                } else {
                    footer = footer.child(ui::action_button(
                        "power-cancel-close2",
                        "Close",
                        ButtonVariant::Secondary,
                        false,
                        &t,
                        cx.listener(|_this, _, _, cx| cx.quit()),
                    ));
                }
            }
            _ => {
                footer = footer.child(ui::action_button(
                    "power-idle-close",
                    "Close",
                    ButtonVariant::Secondary,
                    false,
                    &t,
                    cx.listener(|_this, _, _, cx| cx.quit()),
                ));
            }
        }

        let card = ui::card(&t)
            .flex_1()
            .min_h(px(0.0))
            .child(ui::section_title_row(
                "Discrete GPU Power",
                ui::status_pill(pill_text, pill_tone, &t),
                &t,
            ))
            .child(body)
            .child(footer);

        div()
            .flex()
            .flex_col()
            .size_full()
            .font_family(theme::UI_FONT)
            .bg(rgb(t.surface))
            .text_color(rgb(t.text_primary))
            .child(self.render_top_bar(&t, running || active && running, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .p(px(12.0))
                    .child(card),
            )
    }
}

pub fn run_power_window() {
    let Some(guard) = acquire_window() else {
        return;
    };
    let running = Arc::new(AtomicBool::new(false));
    let running_for_close = running.clone();
    gpui_platform::application()
        .with_assets(assets::CenterAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            let bounds = Bounds::centered(None, size(px(720.0), px(640.0)), cx);
            let _ = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_decorations: Some(WindowDecorations::Client),
                    titlebar: None,
                    app_id: Some("gigamate-center".into()),
                    window_min_size: Some(size(px(560.0), px(420.0))),
                    ..Default::default()
                },
                move |window, cx| {
                    window.set_window_title("GigaMate — Discrete GPU Power");
                    let flag = running_for_close.clone();
                    window.on_window_should_close(cx, move |_window, _cx| {
                        !flag.load(Ordering::SeqCst)
                    });
                    let view = cx.new(|cx| PowerWindowApp::new(guard, running.clone(), window, cx));
                    cx.new(|cx| gpui_component::Root::new(view, window, cx))
                },
            );
        });
}
