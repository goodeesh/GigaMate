//! Center IPC: the existing unix socket (`ACTIVATE` / `QUIT` / `SNAPSHOT`).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IpcCommand {
    Activate,
    Quit,
    Snapshot,
}

pub fn parse_command(line: &str) -> Option<IpcCommand> {
    match line.trim().to_uppercase().as_str() {
        "ACTIVATE" => Some(IpcCommand::Activate),
        "QUIT" => Some(IpcCommand::Quit),
        "SNAPSHOT" => Some(IpcCommand::Snapshot),
        _ => None,
    }
}

/// Core-command socket. Must *not* be the Center GUI's socket: Center unlinks
/// and binds its own path, and a second owner would steal activations and
/// remove Center's socket on shutdown.
pub fn socket_path() -> PathBuf {
    crate::world::runtime_dir().join(format!("gigamate-core-{}.sock", crate::world::uid()))
}

/// Center's single-instance/activation socket (owned by the GUI).
pub fn center_socket_path() -> PathBuf {
    crate::world::runtime_dir().join(format!("gigamate-center-{}.sock", crate::world::uid()))
}

/// `daemon.open_center`: activate an existing Center, else tell the caller to
/// spawn one. Center does not acknowledge ACTIVATE, so a successful send is
/// the signal.
pub fn activate_center() -> bool {
    let Ok(mut stream) = UnixStream::connect(center_socket_path()) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    stream.write_all(b"ACTIVATE\n").is_ok()
}

pub fn lock_path() -> PathBuf {
    crate::world::runtime_dir().join(format!("gigamate-tray-{}.lock", crate::world::uid()))
}

/// Single-instance guard: same file the Python tray uses (we replace it).
/// The returned `File` **must be kept alive for the process lifetime**; dropping
/// it releases the flock and lets a second core start.
pub fn acquire_instance_lock() -> Option<std::fs::File> {
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    use std::os::unix::io::AsRawFd;
    let path = lock_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new("/tmp")));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .ok()?;
    // LOCK_EX | LOCK_NB
    if unsafe { flock(file.as_raw_fd(), 2 | 4) == 0 } {
        Some(file)
    } else {
        None
    }
}

pub struct IpcServer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    socket: PathBuf,
}

impl IpcServer {
    pub fn start(tx: Sender<IpcCommand>, state_path: PathBuf) -> Option<Self> {
        let socket = socket_path();
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::Builder::new()
            .name("gigamate-ipc".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stop_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    handle_client(stream, &tx, &state_path);
                }
            })
            .ok()?;
        Some(IpcServer { stop, handle: Some(handle), socket })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock accept().
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn handle_client(stream: UnixStream, tx: &Sender<IpcCommand>, state_path: &PathBuf) {
    let Ok(mut writer) = stream.try_clone() else { return };
    let reader = BufReader::new(stream);
    for line in reader.lines().take(1) {
        let Ok(line) = line else { return };
        let Some(cmd) = parse_command(&line) else { return };
        if cmd == IpcCommand::Snapshot {
            let body = std::fs::read_to_string(state_path).unwrap_or_else(|_| "{}".into());
            let _ = writeln!(writer, "{body}");
            return;
        }
        let _ = tx.send(cmd);
        let _ = writeln!(writer, "ok");
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_commands() {
        assert_eq!(parse_command("ACTIVATE\n"), Some(IpcCommand::Activate));
        assert_eq!(parse_command("quit"), Some(IpcCommand::Quit));
        assert_eq!(parse_command("SNAPSHOT"), Some(IpcCommand::Snapshot));
        assert_eq!(parse_command("nope"), None);
    }
}
