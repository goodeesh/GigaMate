//! Hardware hotkeys: raw HID reports on the vendor interface (port of
//! `hotkeys.py`'s default specs + custom mapping).

use std::io::{ErrorKind, Read};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::json::JsonValue;

pub const ACTION_MODE_SWITCH: &str = "mode_switch";
pub const ACTION_OPEN_CENTER: &str = "open_center";
pub const ACTION_BACKLIGHT_CYCLE: &str = "backlight_cycle";

#[derive(Debug, Clone, PartialEq)]
pub struct HotkeySpec {
    pub interface: u8,
    pub report_id: u8,
    pub payload: Vec<u8>,
    pub action: String,
}

pub fn default_specs() -> Vec<HotkeySpec> {
    vec![
        HotkeySpec { interface: 2, report_id: 4, payload: vec![0x00, 0x00, 0x84], action: ACTION_MODE_SWITCH.into() },
        HotkeySpec { interface: 2, report_id: 4, payload: vec![0x00, 0x00, 0x91], action: ACTION_OPEN_CENTER.into() },
        HotkeySpec { interface: 2, report_id: 4, payload: vec![0x01], action: ACTION_BACKLIGHT_CYCLE.into() },
    ]
}

fn spec_from_value(action: &str, value: &JsonValue) -> Option<HotkeySpec> {
    let iface = value.get_i64("interface")?;
    let report_id = value.get_i64("report_id")?;
    let payload_hex = value.get_str("payload")?.replace(' ', "");
    if payload_hex.len() % 2 != 0 || payload_hex.is_empty() {
        return None;
    }
    let mut payload = Vec::new();
    let bytes = payload_hex.as_bytes();
    for pair in bytes.chunks(2) {
        let s = std::str::from_utf8(pair).ok()?;
        payload.push(u8::from_str_radix(s, 16).ok()?);
    }
    Some(HotkeySpec {
        interface: u8::try_from(iface).ok()?,
        report_id: u8::try_from(report_id).ok()?,
        payload,
        action: action.to_string(),
    })
}

/// Defaults first, then `hotkey_overrides`, then `custom_hotkeys` (first wins
/// per action, exactly like `merge_hotkey_specs`).
pub fn specs_from_cfg(cfg: &JsonValue) -> Vec<HotkeySpec> {
    let mut specs = default_specs();
    for key in ["hotkey_overrides", "custom_hotkeys"] {
        let Some(JsonValue::Object(map)) = cfg.get(key) else {
            continue;
        };
        for (action, value) in map {
            if specs.iter().any(|s| &s.action == action) {
                continue;
            }
            if let Some(spec) = spec_from_value(action, value) {
                specs.push(spec);
            }
        }
    }
    specs
}

pub fn match_report<'a>(
    specs: &'a [HotkeySpec],
    data: &[u8],
    interface: Option<u8>,
) -> Option<&'a str> {
    if data.is_empty() {
        return None;
    }
    for spec in specs {
        if let Some(iface) = interface {
            if spec.interface != iface {
                continue;
            }
        }
        if data[0] != spec.report_id {
            continue;
        }
        let end = 1 + spec.payload.len();
        if data.len() >= end && data[1..end] == spec.payload[..] {
            return Some(&spec.action);
        }
    }
    None
}

pub struct HotkeyListener {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    stop_pipe: Option<(i32, i32)>,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x001;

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

impl HotkeyListener {
    pub fn start(specs: Vec<HotkeySpec>, tx: Sender<String>) -> Option<Self> {
        let node = crate::hid::find_vendor_node()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let stop_pipe = create_pipe();
        let stop_fd = stop_pipe.map(|(read, _)| read).unwrap_or(-1);
        let handle = thread::Builder::new()
            .name("gigamate-hotkeys".into())
            .spawn(move || {
                let Ok(mut file) = std::fs::File::open(&node.path) else {
                    return;
                };
                let file_fd = file.as_raw_fd();
                let mut buf = [0u8; 64];
                loop {
                    if stop_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    if stop_fd >= 0 {
                        let mut fds = [
                            PollFd { fd: file_fd, events: POLLIN, revents: 0 },
                            PollFd { fd: stop_fd, events: POLLIN, revents: 0 },
                        ];
                        let ready = unsafe { poll(fds.as_mut_ptr(), 2, -1) };
                        if ready < 0 {
                            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        }
                        if fds[1].revents & POLLIN != 0 {
                            break;
                        }
                        if fds[0].revents & POLLIN == 0 {
                            continue;
                        }
                    }
                    match file.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Some(action) = match_report(&specs, &buf[..n], Some(2)) {
                                if tx.send(action.to_string()).is_err() {
                                    break;
                                }
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .ok()?;
        Some(HotkeyListener {
            stop,
            handle: Some(handle),
            stop_pipe,
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some((_, write_fd)) = self.stop_pipe {
            let byte = [1u8];
            unsafe {
                write(write_fd, byte.as_ptr() as *const _, 1);
            }
        }
        if self.stop_pipe.is_some() {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        } else {
            // No self-pipe: the reader blocks in read(2); detach it.
            let _ = self.handle.take();
        }
        if let Some((read_fd, write_fd)) = self.stop_pipe.take() {
            unsafe {
                close(read_fd);
                close(write_fd);
            }
        }
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_default_reports() {
        let specs = default_specs();
        assert_eq!(match_report(&specs, &[4, 0, 0, 0x84], Some(2)), Some(ACTION_MODE_SWITCH));
        assert_eq!(match_report(&specs, &[4, 0, 0, 0x91], Some(2)), Some(ACTION_OPEN_CENTER));
        assert_eq!(match_report(&specs, &[4, 0x01], Some(2)), Some(ACTION_BACKLIGHT_CYCLE));
        assert_eq!(match_report(&specs, &[4, 0x02], Some(2)), None);
        assert_eq!(match_report(&specs, &[4, 0, 0, 0x84], Some(1)), None);
    }

    #[test]
    fn custom_specs_first_win() {
        let cfg = crate::json::JsonValue::obj(vec![
            (
                "custom_hotkeys",
                crate::json::JsonValue::obj(vec![(
                    "mode_switch",
                    crate::json::JsonValue::obj(vec![
                        ("interface", crate::json::JsonValue::Int(2)),
                        ("report_id", crate::json::JsonValue::Int(5)),
                        ("payload", crate::json::JsonValue::Str("ab".into())),
                    ]),
                )]),
            ),
            (
                "hotkey_overrides",
                crate::json::JsonValue::obj(vec![(
                    "open_center",
                    crate::json::JsonValue::obj(vec![
                        ("interface", crate::json::JsonValue::Int(2)),
                        ("report_id", crate::json::JsonValue::Int(5)),
                        ("payload", crate::json::JsonValue::Str("cd".into())),
                    ]),
                )]),
            ),
        ]);
        let specs = specs_from_cfg(&cfg);
        // Defaults win for mode_switch; overrides add open_center only if the
        // action is not already present (it is, so the default stays).
        assert!(specs.iter().any(|s| s.action == ACTION_MODE_SWITCH && s.report_id == 4));
        assert!(specs.iter().any(|s| s.action == ACTION_OPEN_CENTER && s.report_id == 4));
    }
}
