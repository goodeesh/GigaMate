//! `gigamate-powerd` entry point.
//!
//! Event loop: D-Bus interfaces (`org.gigamate.Power1` +
//! `org.freedesktop.UPower.PowerProfiles`) are served by a blocking zbus
//! connection; `/run/gigamate/power-event` (inotify), login1
//! `PrepareForSleep(false)` and a bounded 30 s safety tick all funnel into one
//! level-triggered `Engine::reconcile` (P1/P6/P7).

mod dbus_api;
mod drift;
mod idle_diag;
mod knobs;
mod policy;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gigamate_common::inotify::InotifyWatcher;
use gigamate_common::wake_pipe::WakePipe;

use dbus_api::{
    emit_pending, name_has_owner, Engine, PpdService, PowerService, LEGACY_PPD_DEST,
    LEGACY_PPD_PATH, POWER_INTERFACE, POWER_PATH, PPD_DEST, PPD_PATH,
};

/// Bounded safety tick: the drift guard re-verifies at most this often even
/// with no events (P6). Named in docs/ARCHITECTURE.md.
const VERIFY_TICK: Duration = Duration::from_secs(30);
const EVENT_DIR: &str = "/run/gigamate";
const EVENT_FILE: &str = "power-event";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            println!(
                "gigamate-powerd {}\n\nUsage:\n  gigamate-powerd            Run the power daemon\n  gigamate-powerd --status   Print one status JSON (read-only)\n  gigamate-powerd --version  Print version",
                env!("CARGO_PKG_VERSION")
            );
        }
        Some("-V" | "--version") => println!("gigamate-powerd {}", env!("CARGO_PKG_VERSION")),
        Some("--status") => {
            let engine = Engine::new();
            println!("{}", engine.status_json());
        }
        _ => {
            if let Err(err) = run_daemon() {
                eprintln!("gigamate-powerd: {err}");
                std::process::exit(1);
            }
        }
    }
}

fn run_daemon() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Arc::new(Mutex::new(Engine::new()));
    {
        let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
        e.reconcile("startup");
    }

    let conn = zbus::blocking::Connection::system()?;
    conn.request_name(POWER_INTERFACE)?;
    conn.object_server().at(
        POWER_PATH,
        PowerService {
            engine: engine.clone(),
        },
    )?;

    let want_ppd = engine
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .policy
        .own_ppd_dbus;
    // Object-server registration happens once; claiming/releasing the bus
    // name afterwards is handled live in the event loop (own_ppd_dbus toggles
    // via ApplyPolicy must not require a daemon restart).
    let mut ppd_registered = false;
    if want_ppd && !name_has_owner(&conn, PPD_DEST) {
        if conn.request_name(PPD_DEST).is_ok() {
            conn.object_server().at(
                PPD_PATH,
                PpdService {
                    engine: engine.clone(),
                },
            )?;
            ppd_registered = true;
            if !name_has_owner(&conn, LEGACY_PPD_DEST) && conn.request_name(LEGACY_PPD_DEST).is_ok()
            {
                let _ = conn.object_server().at(
                    LEGACY_PPD_PATH,
                    PpdService {
                        engine: engine.clone(),
                    },
                );
            }
            {
                let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                e.ppd_owned = true;
                e.refresh_status();
            }
        }
    } else if want_ppd {
        eprintln!(
            "gigamate-powerd: {PPD_DEST} already owned; starting in coexist mode"
        );
    }

    let wake = WakePipe::new()?;
    let stop = Arc::new(AtomicBool::new(false));
    spawn_sleep_watcher(wake.clone(), stop.clone());

    // Watch the runtime dir for `power-event` touch files from the udev rule
    // and the NetworkManager dispatcher hook.
    let _ = std::fs::create_dir_all(EVENT_DIR);
    let mut watcher = InotifyWatcher::new().ok();
    if let Some(w) = watcher.as_mut() {
        if w.watch_dir(std::path::Path::new(EVENT_DIR)).is_err() {
            watcher = None;
        }
    }

    let mut last_tick = Instant::now();
    let mut last_status_rev = 0u64;
    let mut last_profile_rev = 0u64;

    loop {
        let mut dirty = false;
        let mut reason = "tick";

        let mut fds = vec![libc::pollfd {
            fd: wake.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(w) = watcher.as_ref() {
            fds.push(libc::pollfd {
                fd: w.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 250) };
        if rc > 0 {
            if fds[0].revents & libc::POLLIN != 0 {
                wake.drain();
                dirty = true;
                reason = "resume";
            }
            if fds.len() > 1 && fds[1].revents & libc::POLLIN != 0 {
                if let Some(w) = watcher.as_ref() {
                    let events = w.drain_events();
                    if events.iter().any(|e| e == EVENT_FILE) {
                        dirty = true;
                        reason = "udev";
                    }
                }
            }
        }

        if engine
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .needs_reconcile
        {
            engine
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .needs_reconcile = false;
            dirty = true;
            reason = "profile_change";
        }

        // Live PPD ownership: honor `own_ppd_dbus` changes pushed via
        // ApplyPolicy (e.g. after system_power takeover) without a restart.
        {
            let (want, owned) = {
                let e = engine.lock().unwrap_or_else(|p| p.into_inner());
                (e.policy.own_ppd_dbus, e.ppd_owned)
            };
            if want && !owned && !name_has_owner(&conn, PPD_DEST) {
                if conn.request_name(PPD_DEST).is_ok() {
                    if !ppd_registered
                        && conn
                            .object_server()
                            .at(
                                PPD_PATH,
                                PpdService {
                                    engine: engine.clone(),
                                },
                            )
                            .is_ok()
                    {
                        ppd_registered = true;
                    }
                    if !name_has_owner(&conn, LEGACY_PPD_DEST)
                        && conn.request_name(LEGACY_PPD_DEST).is_ok()
                    {
                        let _ = conn.object_server().at(
                            LEGACY_PPD_PATH,
                            PpdService {
                                engine: engine.clone(),
                            },
                        );
                    }
                    {
                let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                e.ppd_owned = true;
                e.refresh_status();
            }
                }
            } else if !want && owned {
                release_bus_name(&conn, PPD_DEST);
                release_bus_name(&conn, LEGACY_PPD_DEST);
                let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                e.ppd_owned = false;
                e.refresh_status();
            }
        }

        if dirty || last_tick.elapsed() >= VERIFY_TICK {
            engine
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reconcile(reason);
            last_tick = Instant::now();
        }

        emit_pending(&conn, &engine, &mut last_status_rev, &mut last_profile_rev);
    }
}

/// Best-effort `ReleaseName` on the system bus (reply code ignored).
fn release_bus_name(conn: &zbus::blocking::Connection, name: &str) {
    if let Ok(proxy) = zbus::blocking::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) {
        let _: Result<u32, _> = proxy.call("ReleaseName", &(name,));
    }
}

/// Listen for login1 `PrepareForSleep`; on resume poke the event loop so all
/// knobs are re-read and re-applied (some firmware resets them across sleep).
fn spawn_sleep_watcher(wake: WakePipe, stop: Arc<AtomicBool>) {
    let Ok(conn) = zbus::blocking::Connection::system() else {
        return;
    };
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::MessageType::Signal)
        .interface("org.freedesktop.login1.Manager")
        .and_then(|b| b.member("PrepareForSleep"))
        .map(|b| b.build());
    let Ok(rule) = rule else { return };
    let _ = std::thread::Builder::new()
        .name("powerd-sleep".into())
        .spawn(move || {
            let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(8))
            else {
                return;
            };
            for msg in iter.flatten() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok((sleeping,)) = msg.body().deserialize::<(bool,)>() {
                    if !sleeping {
                        wake.wake();
                    }
                }
            }
        });
}
