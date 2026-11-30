//! systemd-logind PrepareForSleep listener (port of `sleep_handler.py`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SleepEvent {
    Prepare,
    Resume,
}

pub struct SleepListener {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SleepListener {
    /// Spawn the listener thread. Returns None when the system bus or logind
    /// is unavailable (sleep handling disabled, like Python).
    pub fn start(tx: Sender<SleepEvent>) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::Builder::new()
            .name("gigamate-sleep".into())
            .spawn(move || {
                let Ok(conn) = zbus::blocking::Connection::system() else {
                    return;
                };
                let rule = zbus::MatchRule::builder()
                    .msg_type(zbus::MessageType::Signal)
                    .interface("org.freedesktop.login1.Manager")
                    .and_then(|b| b.member("PrepareForSleep"))
                    .and_then(|b| b.path("/org/freedesktop/login1"))
                    .map(|b| b.build());
                let Ok(rule) = rule else {
                    return;
                };
                let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(
                    rule,
                    &conn,
                    Some(8),
                ) else {
                    return;
                };
                for msg in iter.flatten() {
                    if stop_thread.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(prepare) = msg.body().deserialize::<bool>() {
                        let event = if prepare {
                            SleepEvent::Prepare
                        } else {
                            SleepEvent::Resume
                        };
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                }
            })
            .ok()?;
        Some(SleepListener { stop, handle: Some(handle) })
    }

    pub fn stop(&mut self) {
        // The listener may be parked in a D-Bus poll; do not block shutdown
        // on it (process exit reaps it).
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.handle.take();
    }
}

impl Drop for SleepListener {
    fn drop(&mut self) {
        self.stop();
    }
}
