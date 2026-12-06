//! Single-instance guard for the GPUI Center, mirroring
//! `get_center_ipc_paths` in `src/gigamate/ui/constants.py`.
//!
//! The first instance binds `gigamate-center-<uid>.sock`; a second launch
//! finds the socket alive, sends `ACTIVATE` (like Qt's
//! `activate_center`), and exits so it never steals focus or duplicates
//! the window. A stale socket (dead owner) is unlinked and rebound.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use gigamate_common::world;

pub fn socket_path() -> PathBuf {
    world::runtime_dir().join(format!("gigamate-center-{}.sock", world::uid()))
}

pub fn lock_path() -> PathBuf {
    world::runtime_dir().join(format!("gigamate-center-{}.lock", world::uid()))
}

pub enum Acquisition {
    /// We own the socket; keep the guard alive for the process lifetime.
    Primary(Guard),
    /// Another Center is alive; it was poked, exit quietly.
    Secondary,
}

/// File + socket guard. Dropping removes the socket file.
pub struct Guard {
    _listener: UnixListener,
    socket: PathBuf,
    _lock: std::fs::File,
    activate_rx: Option<Receiver<()>>,
}

impl Guard {
    /// Take the receiver that fires whenever a secondary instance sends `ACTIVATE`.
    pub fn take_activate_rx(&mut self) -> Option<Receiver<()>> {
        self.activate_rx.take()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Only the path this guard bound; never touch the global default,
        // so unit tests with temp paths can't disturb a live instance.
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Try to become the primary instance for `sock`. A connectable socket
/// means a live owner: send ACTIVATE and report Secondary. Otherwise
/// unlink any stale file and bind.
pub fn try_acquire_at(sock: &Path, lock: &Path) -> Acquisition {
    if let Ok(mut stream) = UnixStream::connect(sock) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
        let _ = stream.write_all(b"ACTIVATE\n");
        return Acquisition::Secondary;
    }
    let _ = std::fs::remove_file(sock);
    let listener = match UnixListener::bind(sock) {
        Ok(l) => l,
        Err(_) => return Acquisition::Secondary, // lost a bind race
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600));
    }
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock);
    let lock_file = match lock_file {
        Ok(f) => f,
        Err(_) => return Acquisition::Secondary,
    };
    let (tx, rx) = mpsc::channel();
    let guard = Guard {
        _listener: listener,
        socket: sock.to_path_buf(),
        _lock: lock_file,
        activate_rx: Some(rx),
    };
    // Drain activation pokes so senders never block and forward ACTIVATE to the
    // GPUI window activator.
    let accept = guard._listener.try_clone().expect("listener clone");
    std::thread::Builder::new()
        .name("gigamate-center-ipc".into())
        .spawn(move || {
            for stream in accept.incoming() {
                let Ok(s) = stream else { break };
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                let reader = BufReader::new(s);
                for line in reader.lines().take(1) {
                    if let Ok(msg) = line {
                        if msg.trim().eq_ignore_ascii_case("ACTIVATE") {
                            let _ = tx.send(());
                        }
                    }
                }
            }
        })
        .ok();
    Acquisition::Primary(guard)
}

pub fn try_acquire() -> Acquisition {
    try_acquire_at(&socket_path(), &lock_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "gigamate-center-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        (dir.join("center.sock"), dir.join("center.lock"))
    }

    #[test]
    fn second_acquire_is_secondary_while_first_lives() {
        let (sock, lock) = tmp("live");
        let _guard = match try_acquire_at(&sock, &lock) {
            Acquisition::Primary(g) => g,
            Acquisition::Secondary => panic!("first acquire must be primary"),
        };
        match try_acquire_at(&sock, &lock) {
            Acquisition::Secondary => {}
            Acquisition::Primary(_) => panic!("second acquire must be secondary"),
        }
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&lock);
    }

    #[test]
    fn stale_socket_is_rebound() {
        let (sock, lock) = tmp("stale");
        // A socket file with no listener behind it.
        let stale = UnixListener::bind(&sock).unwrap();
        drop(stale);
        match try_acquire_at(&sock, &lock) {
            Acquisition::Primary(_) => {}
            Acquisition::Secondary => panic!("stale socket must be rebound"),
        }
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&lock);
    }
}
