//! Non-blocking self-pipe for waking a `poll(2)` loop from worker threads or signal handlers.
//!
//! Zero external crates: uses Linux `pipe2(O_CLOEXEC | O_NONBLOCK)` directly.

use std::ffi::c_void;
use std::io;
use std::os::unix::io::RawFd;
use std::sync::Arc;

const O_CLOEXEC: i32 = 0o2000000;
const O_NONBLOCK: i32 = 0o4000;

extern "C" {
    fn pipe2(fds: *mut i32, flags: i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}

struct WakePipeInner {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl Drop for WakePipeInner {
    fn drop(&mut self) {
        unsafe {
            close(self.read_fd);
            close(self.write_fd);
        }
    }
}

/// A clonable, non-blocking self-pipe. All clones share the underlying file
/// descriptors, which are closed once when the final clone is dropped.
#[derive(Clone)]
pub struct WakePipe {
    inner: Arc<WakePipeInner>,
}

impl WakePipe {
    /// Create a new non-blocking `O_CLOEXEC | O_NONBLOCK` pipe.
    pub fn new() -> io::Result<Self> {
        let mut fds = [0i32; 2];
        if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            inner: Arc::new(WakePipeInner {
                read_fd: fds[0],
                write_fd: fds[1],
            }),
        })
    }

    /// Raw read-end file descriptor suitable for `poll(2)`.
    pub fn read_fd(&self) -> RawFd {
        self.inner.read_fd
    }

    /// Raw write-end file descriptor (e.g. for storing in an `AtomicI32` for an
    /// async-signal-safe signal handler).
    pub fn write_fd(&self) -> RawFd {
        self.inner.write_fd
    }

    /// Async-signal-safe wake on a raw write-end file descriptor.
    pub fn wake_raw(fd: RawFd) {
        if fd < 0 {
            return;
        }
        let byte = [1u8];
        unsafe {
            write(fd, byte.as_ptr() as *const c_void, 1);
        }
    }

    /// Poke the pipe so any thread blocked in `poll(2)` on `read_fd()` wakes immediately.
    pub fn wake(&self) {
        Self::wake_raw(self.inner.write_fd);
    }

    /// Drain all queued wake bytes without blocking.
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        while unsafe { read(self.inner.read_fd, buf.as_mut_ptr() as *mut c_void, buf.len()) } > 0 {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    const POLLIN: i16 = 0x001;

    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }

    fn is_readable(fd: RawFd) -> bool {
        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let n = unsafe { poll(&mut pfd, 1, 0) };
        n > 0 && (pfd.revents & POLLIN) != 0
    }

    #[test]
    fn wake_makes_read_fd_readable_and_drain_clears_it() {
        let pipe = WakePipe::new().expect("pipe2 should succeed");
        assert!(!is_readable(pipe.read_fd()));

        pipe.wake();
        assert!(is_readable(pipe.read_fd()));

        // Multiple wakes collapse into a single drain.
        pipe.wake();
        pipe.wake();
        pipe.drain();
        assert!(!is_readable(pipe.read_fd()));

        // Draining an already-empty pipe must not block.
        pipe.drain();
        assert!(!is_readable(pipe.read_fd()));
    }

    #[test]
    fn clone_shares_pipe_and_survives_clone_drop() {
        let pipe = WakePipe::new().expect("pipe2 should succeed");
        let clone = pipe.clone();
        clone.wake();
        drop(clone);

        assert!(is_readable(pipe.read_fd()));
        pipe.drain();
        assert!(!is_readable(pipe.read_fd()));
    }
}
