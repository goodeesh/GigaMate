//! Automatic user-space WirePlumber drop-in for NVIDIA dGPU HDMI audio.
//!
//! When dGPU gating is enabled (`auto` or `eco`) and no external display is
//! connected to the dGPU, disabling `alsa_card.pci-<audio_bdf>` in WirePlumber
//! prevents PipeWire from holding `/dev/snd/controlC*` open on the dGPU —
//! enabling ~1 s rail-off with zero Bluetooth/AirPods interruption.
//!
//! If an external display is connected to the dGPU (or the user switches to
//! `optimus`), the drop-in is automatically removed so HDMI audio works out of
//! the box.

use std::path::PathBuf;

const DROPIN_NAME: &str = "50-gigamate-disable-nvidia-hdmi.conf";

fn dropin_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".config/wireplumber/wireplumber.conf.d")
            .join(DROPIN_NAME),
    )
}

fn render_conf(audio_bdf: &str) -> String {
    let card = format!("alsa_card.pci-{}", audio_bdf.to_ascii_lowercase().replace(':', "_"));
    format!(
        "# Managed by GigaMate — disables NVIDIA dGPU HDMI audio while no\n\
         # external dGPU display is attached so rail-off never interrupts audio.\n\
         monitor.alsa.rules = [\n  {{\n    matches = [\n      {{ device.name = \"{card}\" }}\n    ]\n    actions = {{\n      update-props = {{\n        device.disabled = true\n      }}\n    }}\n  }}\n]\n"
    )
}

fn restart_wireplumber_if_active() {
    let active = std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "wireplumber.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if active {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "restart", "wireplumber.service"])
            .status();
    }
}

/// Level-triggered sync (O(stat) on quiet ticks): ensures the WirePlumber
/// drop-in matches `want_disabled`, restarting `wireplumber.service` only when
/// the file actually changes on disk.
pub fn sync(audio_bdf: Option<&str>, want_disabled: bool) {
    let Some(path) = dropin_path() else {
        return;
    };
    if want_disabled {
        let Some(bdf) = audio_bdf else {
            return;
        };
        let desired = render_conf(bdf);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(desired.as_str()) {
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::write(&path, desired).is_ok() {
            restart_wireplumber_if_active();
        }
    } else if path.exists() {
        if std::fs::remove_file(&path).is_ok() {
            restart_wireplumber_if_active();
        }
    }
}
