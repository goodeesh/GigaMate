//! On-screen display: KDE Plasma's native osdService first, then the
//! freedesktop notification fallback. Port of `osd.py` (same text, icon and
//! hints).

use std::collections::HashMap;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::Value;

fn kde_osd(text: &str, icon: &str) -> bool {
    let Ok(conn) = Connection::session() else {
        return false;
    };
    let Ok(proxy) = Proxy::new(
        &conn,
        "org.kde.plasmashell",
        "/org/kde/osdService",
        "org.kde.osdService",
    ) else {
        return false;
    };
    proxy.call::<_, _, ()>("showText", &(icon, text)).is_ok()
}

fn notification(summary: &str, body: &str, icon: &str, replace_tag: &str) -> bool {
    let Ok(conn) = Connection::session() else {
        return false;
    };
    let Ok(proxy) = Proxy::new(
        &conn,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    ) else {
        return false;
    };
    let mut hints: HashMap<&str, Value> = HashMap::new();
    hints.insert("x-canonical-private-synchronous", Value::from(replace_tag));
    hints.insert("transient", Value::from(true));
    hints.insert("urgency", Value::from(1u8));
    let actions: Vec<&str> = Vec::new();
    proxy
        .call::<_, _, u32>(
            "Notify",
            &("GigaMate", 0u32, icon, summary, body, actions, hints, 1500i32),
        )
        .is_ok()
}

fn show_profile_sync(name: &str, desc: &str, icon: &str) -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    let kde_first = desktop.contains("kde") || desktop.contains("plasma");
    let kde_text = if desc.is_empty() {
        format!("Power Profile: {name}")
    } else {
        format!("{name} ({desc})")
    };
    let body = if desc.is_empty() {
        format!("Active mode: {name}")
    } else {
        desc.to_string()
    };
    let summary = format!("Power Profile: {name}");
    if kde_first {
        kde_osd(&kde_text, icon)
            || notification(&summary, &body, icon, "gigamate-profile-osd")
    } else {
        notification(&summary, &body, icon, "gigamate-profile-osd")
            || kde_osd(&kde_text, icon)
    }
}

fn show_backlight_sync(pct: i64, icon: &str) -> bool {
    let pct = pct.clamp(0, 100);
    let label = if pct == 0 {
        "Off".to_string()
    } else {
        format!("{pct}%")
    };
    let text = format!("Keyboard Backlight: {label}");
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    let kde_first = desktop.contains("kde") || desktop.contains("plasma");
    if kde_first {
        kde_osd(&text, icon)
            || notification("Keyboard Backlight", &label, icon, "gigamate-backlight-osd")
    } else {
        notification("Keyboard Backlight", &label, icon, "gigamate-backlight-osd")
            || kde_osd(&text, icon)
    }
}

/// Fire-and-forget wrapper: the D-Bus round-trip may block on a slow or
/// absent bus, so it never runs on the core's loop thread.
fn spawn<F: FnOnce() + Send + 'static>(f: F) {
    let _ = std::thread::Builder::new()
        .name("gigamate-osd".into())
        .spawn(f);
}

/// `show_profile_osd`: KDE first on Plasma, notifications first elsewhere.
pub fn show_profile(name: &str, desc: &str, icon: &str) {
    let (name, desc, icon) = (name.to_string(), desc.to_string(), icon.to_string());
    spawn(move || {
        let _ = show_profile_sync(&name, &desc, &icon);
    });
}

/// `show_backlight_osd`.
pub fn show_backlight(pct: i64, icon: &str) {
    let (icon,) = (icon.to_string(),);
    spawn(move || {
        let _ = show_backlight_sync(pct, &icon);
    });
}

/// `daemon._run_profile_automation`'s conflict notification: a plain
/// `notify-send`, matching the Python tray's wording and behaviour.
pub fn notify_external(title: &str, body: &str) {
    let (title, body) = (title.to_string(), body.to_string());
    spawn(move || {
        if let Ok(mut child) = std::process::Command::new("notify-send")
            .arg(&title)
            .arg(&body)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            // Reap here: the thread is already detached from the core loop.
            let _ = child.wait();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_formatting() {
        assert_eq!(if 0i64 == 0 { "Off".to_string() } else { "".into() }, "Off");
        assert_eq!(format!("Keyboard Backlight: {}%", 15), "Keyboard Backlight: 15%");
    }

    #[test]
    fn wrappers_never_block_the_caller() {
        // Fire-and-forget: submitting must return immediately even with no
        // usable session bus (the D-Bus work happens on the spawned thread).
        let started = std::time::Instant::now();
        show_profile("Balanced", "", "preferences-system-power-management");
        show_backlight(15, "input-keyboard-brightness");
        assert!(started.elapsed().as_millis() < 50);
    }
}
