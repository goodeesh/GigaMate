//! Keyboard / pointer idle monitor (port of `gigamate/idle.py`).
//!
//! Discovery mirrors the Python source: scan `/sys/class/input/event*`,
//! drop lid/power/audio/camera names and EV masks without KEY/REL/ABS,
//! optionally keep only built-in devices (i8042/i2c bus, a configured USB
//! vendor/product pair, or a USB ancestor reporting `removable == fixed`).
//! In `internal_only` mode the primary keyboard hidraw node
//! (`HID_PHYS` ending in `/input0`) is watched too, for setups where a key
//! remapper holds `EVIOCGRAB` on the event node.
//!
//! One blocking reader thread per node feeds a single timer thread. After
//! the first idle dispatch the off state is re-asserted while input stays
//! idle: twice at `timeout_sec`, then at most every 60 s (the C2 cap). Any
//! activity resets that cadence to hot and emits `Active` once, debounced
//! to ~0.25 s exactly like `_handle_activity`.
//!
//! `stop()` wakes the reader threads through a self-pipe polled beside each
//! device and joins them, so config reloads and suspend/resume cycles do not
//! accumulate threads or file descriptors.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::world::read_trim;

pub const MIN_TIMEOUT_SEC: u32 = 10;
pub const MAX_TIMEOUT_SEC: u32 = 1800;
// Public config default, kept for the upcoming UI/IPC settings surface.
#[allow(dead_code)]
pub const DEFAULT_TIMEOUT_SEC: u32 = 60;
/// Upper bound for the idle re-assert gap (C2): keeps out-of-band backlight
/// writes from relighting the panel without user input.
pub const REASSERT_MAX_SEC: u32 = 60;

const DEBOUNCE_SEC: f64 = 0.25;
const DISABLED_WAIT_SEC: u64 = 60;

const BUS_USB: u32 = 0x0003;
const BUS_I8042: u32 = 0x0011;
const BUS_I2C: u32 = 0x0018;

const NON_INPUT_NAME_HINTS: &[&str] = &[
    "lid switch",
    "power button",
    "sleep button",
    "video bus",
    "pc speaker",
    "hda ",
    "hd-audio",
    "headphone",
    "headset",
    "hdmi",
    "camera",
    "webcam",
    "hall sensor",
];

const VIRTUAL_DEVICE_HINTS: &[&str] = &["uinput", "virtual", "xwaykeyz", "ydotool", "xdotool"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEvent {
    Idle,
    Active,
}

#[derive(Debug, Clone)]
pub struct IdleConfig {
    /// Seconds of inactivity before `Idle` (clamped to 10..=1800).
    pub timeout_sec: u32,
    pub internal_only: bool,
    pub internal_usb_ids: Vec<(u16, u16)>,
    /// When set, no devices are opened and no events are emitted.
    pub disabled: bool,
}

impl IdleConfig {
    pub fn clamped_timeout(&self) -> u32 {
        clamp_timeout_sec(self.timeout_sec)
    }
}

/// Clamp a timeout into `[MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC]`.
pub fn clamp_timeout_sec(value: u32) -> u32 {
    value.clamp(MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC)
}

/// Gap between idle dispatches: `timeout_sec` for the first two (hot)
/// dispatches, then at most `REASSERT_MAX_SEC` (60 s).
pub fn reassert_gap_sec(timeout_sec: u32, hot_dispatches: u32) -> u32 {
    if hot_dispatches < 2 {
        clamp_timeout_sec(timeout_sec)
    } else {
        REASSERT_MAX_SEC
    }
}

/// Deadline of the next idle dispatch, evaluated at `last_idle`.
///
/// `last_idle` is the cadence instant being evaluated (the current
/// monotonic time, or the previous idle-dispatch instant when probing the
/// re-assert window). Returns `None` while that instant is still before the
/// deadline and `Some(deadline)` once it is reached.
// Used by the idle-monitor tests today and by the upcoming UI/IPC cadence
// consumer; keep the pure helper available.
#[allow(dead_code)]
pub fn next_dispatch_due(
    last_activity: f64,
    last_idle: f64,
    timeout_sec: u32,
    hot: u32,
) -> Option<f64> {
    let gap = reassert_gap_sec(timeout_sec, hot) as f64;
    let due = last_activity + gap;
    if last_idle >= due {
        Some(due)
    } else {
        None
    }
}

// ── sysfs discovery ────────────────────────────────────────────────────

fn text(path: &Path) -> String {
    read_trim(path).unwrap_or_default()
}

fn device_name(sysfs_dir: &Path) -> String {
    for rel in ["device/name", "device/device/name"] {
        let value = text(&sysfs_dir.join(rel));
        if !value.is_empty() {
            return value;
        }
    }
    String::new()
}

fn device_ev_mask(sysfs_dir: &Path) -> u32 {
    for rel in ["device/uevent", "uevent"] {
        let body = text(&sysfs_dir.join(rel));
        for line in body.lines() {
            if let Some(rest) = line.strip_prefix("EV=") {
                let raw = rest.trim();
                let raw = raw.strip_prefix("0x").unwrap_or(raw);
                if let Ok(value) = u32::from_str_radix(raw, 16) {
                    return value;
                }
            }
        }
    }
    0
}

/// True if the node looks like a keyboard / mouse / touchpad.
fn is_input_device(sysfs_dir: &Path) -> bool {
    let name = device_name(sysfs_dir).to_lowercase();
    if !name.is_empty() && NON_INPUT_NAME_HINTS.iter().any(|hint| name.contains(hint)) {
        return false;
    }
    let ev = device_ev_mask(sysfs_dir);
    ev == 0 || ev & 0x07 != 0
}

fn device_phys(sysfs_dir: &Path) -> String {
    for rel in ["device/phys", "device/device/phys"] {
        let value = text(&sysfs_dir.join(rel));
        if !value.is_empty() {
            return value;
        }
    }
    String::new()
}

fn device_bustype(sysfs_dir: &Path) -> Option<u32> {
    for rel in ["device/id/bustype", "device/device/id/bustype"] {
        let raw = text(&sysfs_dir.join(rel));
        if !raw.is_empty() {
            return u32::from_str_radix(raw.trim(), 16).ok();
        }
    }
    None
}

fn device_vid_pid(sysfs_dir: &Path) -> (Option<u16>, Option<u16>) {
    for base in ["device/id", "device/device/id"] {
        let vid = text(&sysfs_dir.join(base).join("vendor"));
        let pid = text(&sysfs_dir.join(base).join("product"));
        if !vid.is_empty() && !pid.is_empty() {
            return (
                u16::from_str_radix(vid.trim(), 16).ok(),
                u16::from_str_radix(pid.trim(), 16).ok(),
            );
        }
    }
    (None, None)
}

fn usb_ids_match(ids: &[(u16, u16)], vid: Option<u16>, pid: Option<u16>) -> bool {
    match (vid, pid) {
        (Some(v), Some(p)) => ids.iter().any(|&(iv, ip)| iv == v && ip == p),
        _ => false,
    }
}

/// True if the USB ancestor in sysfs reports `removable == "fixed"`.
fn is_usb_device_fixed(sysfs_dir: &Path) -> bool {
    let mut cur = match fs::canonicalize(sysfs_dir.join("device")) {
        Ok(path) => path,
        Err(_) => return false,
    };
    for _ in 0..10 {
        let removable = text(&cur.join("removable"));
        if !removable.is_empty() {
            return removable.eq_ignore_ascii_case("fixed");
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    false
}

/// True if an input event node belongs to the built-in keyboard/touchpad.
fn is_internal_input_device(sysfs_dir: &Path, internal_usb_ids: &[(u16, u16)]) -> bool {
    let name = device_name(sysfs_dir).to_lowercase();
    let phys = device_phys(sysfs_dir).to_lowercase();
    if VIRTUAL_DEVICE_HINTS
        .iter()
        .any(|hint| name.contains(hint) || phys.contains(hint))
    {
        return false;
    }
    match device_bustype(sysfs_dir) {
        Some(BUS_I8042) | Some(BUS_I2C) => true,
        Some(BUS_USB) => {
            let (vid, pid) = device_vid_pid(sysfs_dir);
            if usb_ids_match(internal_usb_ids, vid, pid) {
                return true;
            }
            is_usb_device_fixed(sysfs_dir)
        }
        _ => false,
    }
}

fn openable(path: &Path) -> bool {
    File::open(path).is_ok()
}

fn sorted_entries(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(iter) => iter
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.starts_with(prefix))
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    entries.sort();
    entries
}

fn uevent_field<'a>(body: &'a str, key: &str) -> &'a str {
    body.lines()
        .find_map(|line| line.strip_prefix(key))
        .map(|value| value.trim())
        .unwrap_or("")
}

/// Readable `/dev/hidraw*` nodes for the built-in USB keyboard.
fn list_internal_hidraw_nodes(
    sysfs_root: &Path,
    dev_root: &Path,
    internal_usb_ids: &[(u16, u16)],
) -> Vec<PathBuf> {
    let mut nodes = Vec::new();
    for entry in sorted_entries(sysfs_root, "hidraw") {
        let uev = text(&entry.join("device").join("uevent"));
        if uev.is_empty() {
            continue;
        }
        if !uevent_field(&uev, "HID_PHYS=").ends_with("/input0") {
            continue;
        }
        let hid_name = uevent_field(&uev, "HID_NAME=");
        let hid_id = uevent_field(&uev, "HID_ID=");
        let parts: Vec<&str> = hid_id.split(':').collect();
        if parts.len() != 3 {
            continue;
        }
        let bus = u32::from_str_radix(parts[0], 16).ok();
        let vid = u16::from_str_radix(parts[1], 16).ok();
        let pid = u16::from_str_radix(parts[2], 16).ok();
        if bus != Some(BUS_USB) {
            continue;
        }
        let matched = usb_ids_match(internal_usb_ids, vid, pid)
            || (hid_name.to_lowercase().contains("keyboard") && is_usb_device_fixed(&entry));
        if !matched {
            continue;
        }
        let Some(base) = entry.file_name() else {
            continue;
        };
        let dev_path = dev_root.join(base);
        if openable(&dev_path) {
            nodes.push(dev_path);
        }
    }
    nodes
}

/// `/dev/input/event*` nodes that can produce user activity.
fn list_input_event_nodes(
    sysfs_root: &Path,
    dev_root: &Path,
    internal_only: bool,
    internal_usb_ids: &[(u16, u16)],
) -> Vec<PathBuf> {
    let mut nodes = Vec::new();
    for node in sorted_entries(dev_root, "event") {
        let Some(base) = node.file_name() else {
            continue;
        };
        let sysfs_dir = sysfs_root.join(base);
        if !is_input_device(&sysfs_dir) {
            continue;
        }
        if internal_only && !is_internal_input_device(&sysfs_dir, internal_usb_ids) {
            continue;
        }
        nodes.push(node);
    }
    if internal_only {
        // hidraw lives beside input under the same /sys/class (or test root).
        let hidraw_root = sysfs_root
            .parent()
            .map(|p| p.join("hidraw"))
            .unwrap_or_else(|| std::path::PathBuf::from("/sys/class/hidraw"));
        let dev_root_hidraw = if dev_root.ends_with("input") {
            dev_root.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| dev_root.to_path_buf())
        } else {
            dev_root.to_path_buf()
        };
        nodes.extend(list_internal_hidraw_nodes(
            &hidraw_root,
            &dev_root_hidraw,
            internal_usb_ids,
        ));
    }
    nodes
}

// ── monitor ────────────────────────────────────────────────────────────

struct State {
    last_activity: f64,
    last_idle: Option<f64>,
    last_active_dispatch: f64,
    idle: bool,
    hot: u32,
}

struct Shared {
    stop: std::sync::Arc<AtomicBool>,
    timeout_sec: u32,
    start: Instant,
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn handle_activity(&self, tx: &Sender<IdleEvent>) {
        let now = self.now();
        let mut state = self.lock();
        state.last_activity = now;
        let was_idle = state.idle;
        state.idle = false;
        state.hot = 0;
        if was_idle && now - state.last_active_dispatch >= DEBOUNCE_SEC {
            state.last_active_dispatch = now;
            let _ = tx.send(IdleEvent::Active);
        }
        drop(state);
        if was_idle {
            self.wake.notify_all();
        }
    }
}

pub struct IdleMonitor {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    timer: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
    /// Self-pipe that wakes the reader threads out of `poll(2)` on stop.
    stop_pipe: Option<(i32, i32)>,
    running: bool,
}

impl IdleMonitor {
    /// Start watching input. Returns `None` when no readable device exists
    /// (mirrors Python `IdleMonitor.start`). A disabled monitor starts
    /// without opening devices and never emits `Idle`.
    pub fn start(cfg: IdleConfig, tx: Sender<IdleEvent>) -> Option<Self> {
        let timeout_sec = cfg.clamped_timeout();
        let shared = Arc::new(Shared {
            stop: std::sync::Arc::new(AtomicBool::new(false)),
            timeout_sec,
            start: Instant::now(),
            state: Mutex::new(State {
                last_activity: 0.0,
                last_idle: None,
                last_active_dispatch: 0.0,
                idle: false,
                hot: 0,
            }),
            wake: Condvar::new(),
        });
        let stop = shared.stop.clone();
        let mut workers = Vec::new();
        let mut stop_pipe = None;

        if !cfg.disabled {
            let nodes = list_input_event_nodes(
                Path::new("/sys/class/input"),
                Path::new("/dev/input"),
                cfg.internal_only,
                &cfg.internal_usb_ids,
            );
            let openable_nodes: Vec<PathBuf> = nodes.into_iter().filter(|n| openable(n)).collect();
            if openable_nodes.is_empty() {
                return None;
            }
            let pipe = create_pipe();
            stop_pipe = pipe;
            let stop_fd = pipe.map(|(read, _)| read).unwrap_or(-1);
            for node in openable_nodes {
                let shared = shared.clone();
                let tx = tx.clone();
                let path = node.clone();
                let name = format!(
                    "GigaMateIdle-{}",
                    node.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("node")
                );
                if let Ok(handle) = thread::Builder::new()
                    .name(name)
                    .spawn(move || reader_loop(path, shared, tx, stop_fd))
                {
                    workers.push(handle);
                }
            }
            if workers.is_empty() {
                return None;
            }
        }

        let timer_shared = shared.clone();
        let disabled = cfg.disabled;
        let timer = thread::Builder::new()
            .name("GigaMateIdleMonitor".into())
            .spawn(move || timer_loop(timer_shared, tx, disabled))
            .ok()?;

        Some(IdleMonitor {
            shared,
            stop,
            timer: Some(timer),
            workers,
            stop_pipe,
            running: true,
        })
    }

    /// Reset the inactivity countdown without emitting an `Active` event
    /// (called when an explicit RGB color/brightness or profile-RGB change
    /// lights up the keyboard so it stays visible for the full timeout).
    pub fn reset_idle_timer(&self) {
        let now = self.shared.now();
        let mut state = self.shared.lock();
        state.last_activity = now;
        state.idle = false;
        state.hot = 0;
        drop(state);
        self.shared.wake.notify_all();
    }

    pub fn stop(&mut self) {
        if !self.running {
            return;
        }
        self.stop.store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
        if let Some((_, write_fd)) = self.stop_pipe {
            let byte = [1u8];
            unsafe {
                write(write_fd, byte.as_ptr() as *const _, 1);
            }
        }
        if let Some(timer) = self.timer.take() {
            let _ = timer.join();
        }
        if self.stop_pipe.is_some() {
            for worker in self.workers.drain(..) {
                let _ = worker.join();
            }
        } else {
            // No self-pipe: readers block in read(2) and cannot be joined.
            self.workers.clear();
        }
        if let Some((read_fd, write_fd)) = self.stop_pipe.take() {
            unsafe {
                close(read_fd);
                close(write_fd);
            }
        }
        self.running = false;
    }

    pub fn running(&self) -> bool {
        self.running
            && !self.stop.load(Ordering::SeqCst)
            && self
                .timer
                .as_ref()
                .map(|timer| !timer.is_finished())
                .unwrap_or(false)
    }

    /// Seconds since the last input event across the watched devices
    /// (keyboard, touchpad, ...). Counts from monitor start before the first
    /// event, so a freshly started monitor reads as "user just active".
    pub fn idle_secs(&self) -> f64 {
        let state = self.shared.lock();
        (self.shared.now() - state.last_activity).max(0.0)
    }
}

impl Drop for IdleMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn duration(secs: f64) -> Duration {
    if !secs.is_finite() || secs <= 0.0 {
        Duration::from_millis(0)
    } else {
        Duration::from_secs_f64(secs)
    }
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x001;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;

extern "C" {
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}

fn create_pipe() -> Option<(i32, i32)> {
    let mut fds = [0i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } == 0 {
        Some((fds[0], fds[1]))
    } else {
        None
    }
}

fn reader_loop(path: PathBuf, shared: Arc<Shared>, tx: Sender<IdleEvent>, stop_fd: i32) {
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(_) => return,
    };
    let file_fd = file.as_raw_fd();
    let mut buf = [0u8; 8192];
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        if stop_fd >= 0 {
            // Wake on input or on stop, without ever blocking in read(2).
            let mut fds = [
                PollFd {
                    fd: file_fd,
                    events: POLLIN,
                    revents: 0,
                },
                PollFd {
                    fd: stop_fd,
                    events: POLLIN,
                    revents: 0,
                },
            ];
            let ready = unsafe { poll(fds.as_mut_ptr(), 2, -1) };
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if fds[1].revents & (POLLIN | POLLERR | POLLHUP | POLLNVAL) != 0 {
                break;
            }
            if fds[0].revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
                break;
            }
            if fds[0].revents & POLLIN == 0 {
                continue;
            }
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => shared.handle_activity(&tx),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn timer_loop(shared: Arc<Shared>, tx: Sender<IdleEvent>, disabled: bool) {
    let mut state = shared.lock();
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        if disabled {
            let (guard, _) = shared
                .wake
                .wait_timeout(state, Duration::from_secs(DISABLED_WAIT_SEC))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            continue;
        }

        let now = shared.now();
        let timeout = shared.timeout_sec as f64;

        let wait = if state.idle {
            // Re-assert while input stays idle: `gap` after the last dispatch.
            let gap = reassert_gap_sec(shared.timeout_sec, state.hot) as f64;
            let due = state.last_idle.map(|last| last + gap).unwrap_or(now);
            if now >= due {
                state.last_idle = Some(now);
                state.hot = state.hot.saturating_add(1);
                let _ = tx.send(IdleEvent::Idle);
                drop(state);
                state = shared.lock();
                continue;
            }
            due - now
        } else {
            let due = state.last_activity + timeout;
            if now >= due {
                state.idle = true;
                state.last_idle = Some(now);
                state.hot = 1;
                let _ = tx.send(IdleEvent::Idle);
                drop(state);
                state = shared.lock();
                continue;
            }
            due - now
        };

        let (guard, _) = shared
            .wake
            .wait_timeout(state, duration(wait))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state = guard;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn gap_is_timeout_while_hot_then_60s() {
        assert_eq!(reassert_gap_sec(10, 0), 10);
        assert_eq!(reassert_gap_sec(10, 1), 10);
        assert_eq!(reassert_gap_sec(10, 2), 60);
        assert_eq!(reassert_gap_sec(10, 3), 60);
        assert_eq!(reassert_gap_sec(300, 2), 60);
        assert_eq!(reassert_gap_sec(1800, 0), 1800);
    }

    #[test]
    fn clamp_matches_python_bounds() {
        assert_eq!(clamp_timeout_sec(0), 10);
        assert_eq!(clamp_timeout_sec(9), 10);
        assert_eq!(clamp_timeout_sec(10), 10);
        assert_eq!(clamp_timeout_sec(900), 900);
        assert_eq!(clamp_timeout_sec(1800), 1800);
        assert_eq!(clamp_timeout_sec(5000), 1800);
        let cfg = IdleConfig {
            timeout_sec: 3,
            internal_only: false,
            internal_usb_ids: Vec::new(),
            disabled: false,
        };
        assert_eq!(cfg.clamped_timeout(), 10);
    }

    #[test]
    fn due_is_none_before_deadline_and_some_after() {
        assert_eq!(next_dispatch_due(100.0, 109.9, 10, 0), None);
        assert_eq!(next_dispatch_due(100.0, 110.0, 10, 0), Some(110.0));
        assert_eq!(next_dispatch_due(100.0, 130.0, 10, 0), Some(110.0));
        // Timeout is clamped to the 10 s floor.
        assert_eq!(next_dispatch_due(0.0, 9.0, 1, 0), None);
        assert_eq!(next_dispatch_due(0.0, 10.0, 1, 0), Some(10.0));
        // After two hot dispatches the gap is 60 s.
        assert_eq!(next_dispatch_due(100.0, 159.0, 10, 2), None);
        assert_eq!(next_dispatch_due(100.0, 160.0, 10, 2), Some(160.0));
    }

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "gigamate-idle-{}-{}-{}",
            std::process::id(),
            nanos,
            tag
        ))
    }

    fn put(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    #[test]
    fn denylist_and_ev_mask_filter_events() {
        let root = temp_root("events");
        let sys = root.join("sys/class/input");
        let dev = root.join("dev/input");

        put(&sys, "event0/device/name", "Power Button");
        put(&sys, "event0/device/uevent", "EV=0x21\n");
        put(&dev, "event0", "");

        put(&sys, "event1/device/name", "AT Translated Set 2 keyboard");
        put(&sys, "event1/device/uevent", "EV=0x120013\n");
        put(&sys, "event1/device/id/bustype", "0011\n");
        put(&dev, "event1", "");

        // Name is harmless but the EV mask has no KEY/REL/ABS bits (the
        // Python rule tests `ev & 0x07`; SW-only devices are caught by the
        // name denylist in practice).
        put(&sys, "event2/device/name", "Some Button");
        put(&sys, "event2/device/uevent", "EV=0x10\n");
        put(&dev, "event2", "");

        assert!(!is_input_device(&sys.join("event0")));
        assert!(is_input_device(&sys.join("event1")));
        assert!(!is_input_device(&sys.join("event2")));
        assert!(is_internal_input_device(&sys.join("event1"), &[]));

        let nodes = list_input_event_nodes(&sys, &dev, false, &[]);
        assert_eq!(nodes, vec![dev.join("event1")]);
        let internal = list_input_event_nodes(&sys, &dev, true, &[]);
        assert_eq!(internal, vec![dev.join("event1")]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hidraw_only_primary_keyboard_interface() {
        let root = temp_root("hidraw");
        let sys = root.join("sys/class/hidraw");
        let dev = root.join("dev");

        put(
            &sys,
            "hidraw0/device/uevent",
            "HID_NAME=GigaMate Keyboard\nHID_ID=0003:1234:5678\nHID_PHYS=usb-0000:00:14.0-2/input0\n",
        );
        put(&dev, "hidraw0", "");
        put(
            &sys,
            "hidraw1/device/uevent",
            "HID_NAME=GigaMate Keyboard RGB\nHID_ID=0003:1234:5678\nHID_PHYS=usb-0000:00:14.0-2/input1\n",
        );
        put(&dev, "hidraw1", "");

        let nodes = list_internal_hidraw_nodes(&sys, &dev, &[(0x1234, 0x5678)]);
        assert_eq!(nodes, vec![dev.join("hidraw0")]);
        assert!(list_internal_hidraw_nodes(&sys, &dev, &[]).is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
