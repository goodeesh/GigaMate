//! Zero-dependency Linux `inotify(7)` directory watcher for `poll(2)` loops.
//!
//! Uses raw Linux syscalls (`inotify_init1`, `inotify_add_watch`, `read`, `close`)
//! with no external crates.

use std::ffi::{c_char, c_void, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::Path;

const IN_NONBLOCK: i32 = 0o4000;
const IN_CLOEXEC: i32 = 0o2000000;

const IN_ATTRIB: u32 = 0x0000_0004;
const IN_CLOSE_WRITE: u32 = 0x0000_0008;
const IN_MOVED_TO: u32 = 0x0000_0080;
const IN_CREATE: u32 = 0x0000_0100;
const IN_DELETE: u32 = 0x0000_0200;

const WATCH_MASK: u32 = IN_CLOSE_WRITE | IN_MOVED_TO | IN_ATTRIB | IN_CREATE | IN_DELETE;

#[repr(C)]
struct InotifyEvent {
    wd: i32,
    mask: u32,
    cookie: u32,
    len: u32,
}

extern "C" {
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, pathname: *const c_char, mask: u32) -> i32;
    fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}

/// Non-blocking `inotify(7)` instance suitable for registration in `poll(2)`.
pub struct InotifyWatcher {
    fd: RawFd,
}

impl InotifyWatcher {
    /// Create a new non-blocking, close-on-exec `inotify` descriptor.
    pub fn new() -> io::Result<Self> {
        let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    /// Watch `dir` for file creation, modification close, atomic rename-in,
    /// metadata updates, and deletion. Returns `Err` cleanly if `dir` does not
    /// exist or cannot be watched.
    pub fn watch_dir(&mut self, dir: &Path) -> io::Result<i32> {
        let c_path = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory path contains interior NUL byte",
            )
        })?;
        let wd = unsafe { inotify_add_watch(self.fd, c_path.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(wd)
    }

    /// Raw file descriptor for use with `poll(2)`.
    pub fn fd(&self) -> RawFd {
        self.fd
    }

    /// Drain all currently queued `inotify` events without blocking and return
    /// the non-empty filenames from each event.
    pub fn drain_events(&self) -> Vec<String> {
        let mut events = Vec::new();
        let mut buf = [0u8; 4096];
        let hdr_size = std::mem::size_of::<InotifyEvent>();

        loop {
            let n = unsafe { read(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            let n = n as usize;
            let mut offset = 0usize;
            while offset + hdr_size <= n {
                let ev = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const InotifyEvent)
                };
                let name_start = offset + hdr_size;
                let name_len = ev.len as usize;
                let next = name_start.saturating_add(name_len);
                if next > n {
                    break;
                }
                if name_len > 0 {
                    let raw = &buf[name_start..next];
                    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                    if end > 0 {
                        events.push(String::from_utf8_lossy(&raw[..end]).into_owned());
                    }
                }
                offset = next;
            }
        }
        events
    }
}

impl Drop for InotifyWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                close(self.fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "gigamate-inotify-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn watches_file_write_and_drains_non_blocking() {
        let dir = unique_temp_dir("write");
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let mut watcher = InotifyWatcher::new().expect("inotify_init1 should succeed");
        assert!(watcher.fd() >= 0);
        let wd = watcher.watch_dir(&dir).expect("watch_dir should succeed");
        assert!(wd >= 0);

        let file_path = dir.join("test-event.json");
        std::fs::write(&file_path, r#"{"ok":true}"#).expect("write test-event.json");

        let events = watcher.drain_events();
        assert!(
            events.iter().any(|name| name == "test-event.json"),
            "expected test-event.json in drained events, got: {events:?}"
        );

        // Subsequent drain must return empty without blocking.
        let again = watcher.drain_events();
        assert!(
            again.is_empty(),
            "expected empty second drain, got: {again:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_missing_dir_returns_err_cleanly() {
        let missing = unique_temp_dir("does-not-exist");
        let _ = std::fs::remove_dir_all(&missing);

        let mut watcher = InotifyWatcher::new().expect("inotify_init1 should succeed");
        let res = watcher.watch_dir(&missing);
        assert!(res.is_err(), "watching missing dir should return Err");
    }
}
