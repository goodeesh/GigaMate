//! Center IPC: the existing unix socket (`ACTIVATE` / `QUIT` / `SNAPSHOT`).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Sender, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::json::JsonValue;

#[derive(Debug, Clone, PartialEq)]
pub enum IpcCommand {
    Activate,
    Quit,
    Snapshot,
    Rpc { cmd: String, payload: JsonValue },
}

pub struct IpcRequest {
    pub cmd: IpcCommand,
    pub reply: Option<SyncSender<String>>,
}

pub fn parse_command(line: &str) -> Option<IpcCommand> {
    let trimmed = line.trim();
    if trimmed.starts_with('{') {
        let payload = JsonValue::parse(trimmed)?;
        let cmd = payload.get_str("cmd")?.to_string();
        return Some(IpcCommand::Rpc { cmd, payload });
    }
    match trimmed.to_uppercase().as_str() {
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
    pub fn start(
        tx: Sender<IpcRequest>,
        state_path: PathBuf,
        dgpu: crate::dgpu::service::DgpuHandle,
    ) -> Option<Self> {
        let socket = socket_path();
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).ok()?;
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = thread::Builder::new()
            .name("gigamate-ipc".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stop_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    if active.load(Ordering::SeqCst) >= 32 {
                        // Bound slow/stalled clients without blocking the accept loop.
                        let mut s = stream;
                        let _ = writeln!(s, "{{\"ok\": false, \"error\": \"busy\"}}");
                        continue;
                    }
                    active.fetch_add(1, Ordering::SeqCst);
                    let tx = tx.clone();
                    let state_path = state_path.clone();
                    let dgpu = dgpu.clone();
                    let active = active.clone();
                    let _ = thread::Builder::new()
                        .name("gigamate-ipc-client".into())
                        .spawn(move || {
                            handle_client(stream, &tx, &state_path, &dgpu);
                            active.fetch_sub(1, Ordering::SeqCst);
                        });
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

fn handle_client(
    stream: UnixStream,
    tx: &Sender<IpcRequest>,
    state_path: &PathBuf,
    dgpu: &crate::dgpu::service::DgpuHandle,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(5000)));
    let Ok(mut writer) = stream.try_clone() else { return };
    let reader = BufReader::new(stream);
    for line in reader.lines().take(1) {
        let Ok(line) = line else { return };
        let Some(cmd) = parse_command(&line) else {
            let _ = writeln!(writer, "{{\"ok\": false, \"error\": \"unknown_command\"}}");
            return;
        };
        if matches!(cmd, IpcCommand::Snapshot) {
            let body = std::fs::read_to_string(state_path).unwrap_or_else(|_| "{}".into());
            let _ = writeln!(writer, "{body}");
            return;
        }
        if let IpcCommand::Rpc { ref cmd, ref payload } = cmd {
            if let Some(resp) = crate::dgpu::service::handle_fast_ipc(cmd, payload, dgpu) {
                let _ = writeln!(writer, "{resp}");
                return;
            }
        }
        if matches!(cmd, IpcCommand::Rpc { .. }) {
            let (reply_tx, reply_rx) = sync_channel(1);
            if tx.send(IpcRequest { cmd, reply: Some(reply_tx) }).is_err() {
                let _ = writeln!(writer, "{{\"ok\": false, \"error\": \"daemon_stopping\"}}");
                return;
            }
            let resp = reply_rx
                .recv_timeout(Duration::from_millis(30000))
                .unwrap_or_else(|_| "{\"ok\": false, \"error\": \"timeout\"}".to_string());
            let _ = writeln!(writer, "{resp}");
            return;
        }
        let _ = tx.send(IpcRequest { cmd, reply: None });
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
