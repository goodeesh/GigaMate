//! LampArray HID keyboard backlight (port of `gigamate.lamparray`).
//!
//! Uses the same hidraw feature reports as the Python daemon: the attributes
//! report (id 7) carries the lamp count and reports 6/5 paint every lamp with
//! one 24-bit colour. No USB kernel driver is detached.
#![allow(dead_code)]

use std::fs::{self, File, OpenOptions};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

const SYS_HIDRAW: &str = "/sys/class/hidraw";
const DEV_HIDRAW: &str = "/dev";

/// `lamparray.KEYBOARD_VENDORS`; only 0x0414 is accepted by the scan below.
const GIGABYTE_VID: u16 = 0x0414;

/// HID report IDs / sizes of the Gigabyte LampArray layout.
const ATTRIBUTES_REPORT_ID: u64 = 0x07;
const SET_REPORT_ID: u64 = 0x06;
const ATTRIBUTES_LEN: usize = 23;

extern "C" {
    fn ioctl(fd: RawFd, request: u64, ...) -> i32;
}

/// `lamparray._ioctl`: `_IOC(_IOC_READ|_IOC_WRITE, 'H', number, size)`.
fn ioctl_request(number: u64, size: usize) -> u64 {
    0xC000_0000u64 | ((size as u64) << 16) | ((b'H' as u64) << 8) | number
}

/// A hidraw node that exposes the HID LampArray usage page.
pub struct Keyboard {
    pub path: String,
}

/// Scan `/sys/class/hidraw` for the 0x0414 LampArray keyboard node.
///
/// Unit tests must never open or paint the developer's real keyboard: many
/// RPC tests exercise `rgb.set`, `rgb.off` and `hardware.apply_all`. Returning
/// no device under `cfg(test)` keeps the whole Rust test suite hardware-free.
#[cfg(test)]
pub fn find_keyboard() -> Option<Keyboard> {
    None
}

/// Scan `/sys/class/hidraw` for the 0x0414 LampArray keyboard node.
#[cfg(not(test))]
pub fn find_keyboard() -> Option<Keyboard> {
    let mut nodes: Vec<PathBuf> = fs::read_dir(SYS_HIDRAW)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("hidraw"))
                .unwrap_or(false)
        })
        .collect();
    nodes.sort();
    nodes.iter().find_map(|node| candidate(node))
}

fn candidate(node: &Path) -> Option<Keyboard> {
    let uevent = fs::read_to_string(node.join("device/uevent")).ok()?;
    let (vid, _pid) = parse_hid_id(&uevent)?;
    if vid != GIGABYTE_VID {
        return None;
    }
    let descriptor = fs::read(node.join("device/report_descriptor")).ok()?;
    if !is_lamparray_descriptor(&descriptor) {
        return None;
    }
    let name = node.file_name()?.to_str()?;
    Some(Keyboard {
        path: format!("{DEV_HIDRAW}/{name}"),
    })
}

/// Parse the `HID_ID=bus:vendor:product` uevent line into `(vid, pid)`.
fn parse_hid_id(uevent: &str) -> Option<(u16, u16)> {
    let line = uevent
        .lines()
        .find(|line| line.starts_with("HID_ID="))?;
    let mut parts = line["HID_ID=".len()..].split(':');
    let _bus = u16::from_str_radix(parts.next()?, 16).ok()?;
    let vid = u16::from_str_radix(parts.next()?, 16).ok()?;
    let pid = u16::from_str_radix(parts.next()?, 16).ok()?;
    Some((vid, pid))
}

/// `lamparray.detect_lamparray_keyboard` layout check: usage page 0x59 plus
/// report IDs 1, 5 and 6.
fn is_lamparray_descriptor(descriptor: &[u8]) -> bool {
    contains_pair(descriptor, 0x05, 0x59)
        && [1u8, 5, 6]
            .iter()
            .all(|report| contains_pair(descriptor, 0x85, *report))
}

fn contains_pair(haystack: &[u8], first: u8, second: u8) -> bool {
    haystack
        .windows(2)
        .any(|pair| pair[0] == first && pair[1] == second)
}

impl Keyboard {
    fn open(&self) -> Option<File> {
        OpenOptions::new()
            .read(true)
            .write(true) // O_RDWR, like `os.open(self.path, os.O_RDWR)`
            .open(&self.path)
            .ok()
    }

    /// `LampArrayDevice.lamp_count`: None when the report has zero lamps.
    pub fn lamp_count(&self) -> Option<u16> {
        let file = self.open()?;
        read_lamp_count(file.as_raw_fd())
    }

    /// `LampArrayDevice.set_rgb`: all lamps at one colour scaled by `pct`.
    pub fn set_rgb(&self, r: u8, g: u8, b: u8, pct: i64) -> bool {
        let file = match self.open() {
            Some(file) => file,
            None => return false,
        };
        let fd = file.as_raw_fd();
        let count = match read_lamp_count(fd) {
            Some(count) => count,
            None => return false,
        };
        let (mut clear, mut paint) = set_reports(count, r, g, b, pct);
        // Buffer is dropped with `file` at the end of this scope (closes fd).
        unsafe {
            if ioctl(fd, ioctl_request(SET_REPORT_ID, clear.len()), clear.as_mut_ptr()) < 0 {
                return false;
            }
            if ioctl(fd, ioctl_request(SET_REPORT_ID, paint.len()), paint.as_mut_ptr()) < 0 {
                return false;
            }
        }
        true
    }
}

/// `LampArrayDevice._attributes`: report `[1, 0...]`, count is LE at bytes 1..3.
fn read_lamp_count(fd: RawFd) -> Option<u16> {
    let mut data = [0u8; ATTRIBUTES_LEN];
    data[0] = 1;
    let result = unsafe {
        ioctl(
            fd,
            ioctl_request(ATTRIBUTES_REPORT_ID, data.len()),
            data.as_mut_ptr(),
        )
    };
    if result < 0 {
        return None;
    }
    let count = u16::from_le_bytes([data[1], data[2]]);
    (count > 0).then_some(count)
}

/// The two Reports written by `set_rgb`: `[6,0]` then the 24-bit colour.
fn set_reports(count: u16, r: u8, g: u8, b: u8, pct: i64) -> ([u8; 2], [u8; 10]) {
    let last = count.saturating_sub(1);
    (
        [6, 0],
        [
            5,
            1,
            0,
            0,
            (last & 0xff) as u8,
            (last >> 8) as u8,
            scale_channel(r, pct),
            scale_channel(g, pct),
            scale_channel(b, pct),
            255,
        ],
    )
}

/// Python `max(1, round(c * pct / 100))` with bankers' rounding, except that
/// pct 0 or channel 0 stays off.
fn scale_channel(channel: u8, pct: i64) -> u8 {
    let pct = pct.clamp(0, 100);
    let value = channel as i64;
    if pct == 0 || value == 0 {
        return 0;
    }
    let numerator = value * pct;
    let mut quotient = numerator / 100;
    let remainder = numerator % 100;
    if remainder > 50 || (remainder == 50 && quotient % 2 != 0) {
        quotient += 1;
    }
    quotient.clamp(1, 255) as u8
}

/// Vendor-control hidraw node (USB interface 2) that carries Fn hotkey reports.
pub fn find_vendor_node() -> Option<Keyboard> {
    let entries = std::fs::read_dir("/sys/class/hidraw").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let uevent = std::fs::read_to_string(path.join("device/uevent")).unwrap_or_default();
        let hid_id = uevent
            .lines()
            .find_map(|l| l.strip_prefix("HID_ID="))
            .unwrap_or("");
        let vendor = hid_id.split(':').nth(1).unwrap_or("");
        if u32::from_str_radix(vendor, 16).ok() != Some(0x0414) {
            continue;
        }
        // USB interface number lives beside bInterfaceNumber under the hid dev.
        let iface = std::fs::read_to_string(path.join("device/../bInterfaceNumber"))
            .ok()
            .and_then(|s| u8::from_str_radix(s.trim(), 16).ok());
        if iface == Some(2) {
            let node = path.file_name()?.to_string_lossy().to_string();
            return Some(Keyboard { path: format!("/dev/{node}") });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_python() {
        // (0xC0000000 | 23 << 16 | 'H' << 8 | 7)
        assert_eq!(ioctl_request(0x07, 23), 0xC000_0000 | (23 << 16) | (0x48 << 8) | 7);
        assert_eq!(ioctl_request(0x06, 2), 0xC000_0000 | (2 << 16) | (0x48 << 8) | 6);
    }

    #[test]
    fn hid_id_parsing() {
        let uevent = "DRIVER=hid-generic\nHID_ID=0003:00000414:00008105\nHID_NAME=Keyboard\n";
        assert_eq!(parse_hid_id(uevent), Some((0x0414, 0x8105)));
        assert_eq!(parse_hid_id("HID_NAME=Keyboard\n"), None);
    }

    #[test]
    fn lamparray_descriptor_requires_usage_page_and_reports() {
        let good = [0x06, 0x00, 0xff, 0x05, 0x59, 0x09, 0x01, 0x85, 0x01, 0x85, 0x05, 0x85, 0x06];
        assert!(is_lamparray_descriptor(&good));
        let no_usage = [0x06, 0x00, 0xff, 0x85, 0x01, 0x85, 0x05, 0x85, 0x06];
        assert!(!is_lamparray_descriptor(&no_usage));
        let no_report = [0x05, 0x59, 0x85, 0x01, 0x85, 0x05];
        assert!(!is_lamparray_descriptor(&no_report));
    }

    #[test]
    fn brightness_scaling_matches_python() {
        assert_eq!(scale_channel(255, 0), 0);
        assert_eq!(scale_channel(0, 50), 0);
        assert_eq!(scale_channel(255, 100), 255);
        assert_eq!(scale_channel(128, 50), 64);
        // round(0.5) == 0, then max(1, ...)
        assert_eq!(scale_channel(2, 25), 1);
        // round(1.5) == 2 (ties to even)
        assert_eq!(scale_channel(3, 50), 2);
        assert_eq!(scale_channel(255, 150), 255);
        assert_eq!(scale_channel(255, -10), 0);
    }

    #[test]
    fn set_reports_layout() {
        let (clear, paint) = set_reports(24, 255, 128, 0, 50);
        assert_eq!(clear, [6, 0]);
        assert_eq!(paint, [5, 1, 0, 0, 23, 0, 128, 64, 0, 255]);
        let (_, wide) = set_reports(300, 1, 2, 3, 100);
        assert_eq!(&wide[4..6], &[43, 1]); // (count - 1) & 0xff, >> 8
    }
}
