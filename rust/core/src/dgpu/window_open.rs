//! Raise the single dedicated dGPU power window or spawn a new process.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use gigamate_common::world;

pub fn raise_or_spawn_power_window() {
    let socket = world::dgpu_window_socket_path();
    if let Ok(mut stream) = UnixStream::connect(&socket) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.write_all(b"SHOW\n");
        return;
    }
    let program = if Path::new("/usr/bin/gigamate-center").exists() {
        "/usr/bin/gigamate-center"
    } else {
        "gigamate-center"
    };
    let log_path = world::runtime_dir().join("gigamate-dgpu-power-window.log");
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    let mut cmd = Command::new(program);
    cmd.arg("--dgpu-power-window")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    match cmd.spawn() {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("gigamate-power-window-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(err) => eprintln!("gigamate-core: cannot open dGPU power window: {err}"),
    }
}
