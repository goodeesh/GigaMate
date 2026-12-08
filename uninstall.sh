#!/usr/bin/env bash
set -euo pipefail

NAME="gigamate"
KEEP_CONFIG=false

COLOUR_GREEN='\033[0;32m'
COLOUR_YELLOW='\033[1;33m'
COLOUR_RED='\033[0;31m'
COLOUR_RESET='\033[0m'

info() { echo -e "${COLOUR_GREEN}[INFO]${COLOUR_RESET} $*"; }
warn() { echo -e "${COLOUR_YELLOW}[WARN]${COLOUR_RESET} $*"; }

header() { echo -e "\n[ $* ]\n"; }

usage() {
    echo "Usage: uninstall.sh [--keep-config] [-h|--help]"
    echo "  --keep-config  Keep ~/.config/gigamate/ intact without prompting"
    echo "  -h, --help     Show this help message and exit"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --keep-config) KEEP_CONFIG=true; shift ;;
        -h|--help) usage; exit 0 ;;
        *) warn "Unknown option: $1"; usage >&2; exit 2 ;;
    esac
done

# --- Stop and disable systemd user service ---
header "Systemd user service"

info "Stopping and disabling gigamate.service..."
systemctl --user disable --now gigamate.service 2>/dev/null || true

SERVICE="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigamate.service"
if [ -f "$SERVICE" ]; then
    rm -f "$SERVICE"
    info "Removed: $SERVICE"
fi

# dGPU undervolt watcher (user service)
DGPU_SERVICE="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigamate-dgpu.service"
systemctl --user disable --now gigamate-dgpu.service 2>/dev/null || true
if [ -f "$DGPU_SERVICE" ]; then
    rm -f "$DGPU_SERVICE"
    info "Removed: $DGPU_SERVICE"
fi

# Also clean up old service name
OLD_SERVICE="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigabyte-keyboard-rgb.service"
if [ -f "$OLD_SERVICE" ]; then
    systemctl --user disable --now gigabyte-keyboard-rgb.service 2>/dev/null || true
    rm -f "$OLD_SERVICE"
    info "Removed old service: $OLD_SERVICE"
fi

systemctl --user daemon-reload 2>/dev/null || true

# --- Remove kernel module ---
header "Kernel module"

# NOTE: avoid `producer | grep -q` under `set -o pipefail`: grep -q exits on the
# first match, the producer gets SIGPIPE (141), and the pipeline reports
# failure — so the condition is false even on a match. Read /proc/modules and
# capture command output instead.
if grep -q '^gigamate_acpi ' /proc/modules 2>/dev/null; then
    info "Unloading gigamate_acpi kernel module (needs sudo)..."
    # modprobe -r needs the .ko for the running kernel (absent when it was only
    # built for other kernels), so fall back to rmmod, which works by name.
    sudo modprobe -r gigamate_acpi 2>/dev/null || \
    sudo rmmod gigamate_acpi 2>/dev/null || true
fi

# Remove DKMS registration (auto-rebuild source)
if command -v dkms &>/dev/null; then
    dkms_entries="$(dkms status 2>/dev/null | awk -F, '/^gigamate_acpi/{print $1}' | sort -u || true)"
    if [ -n "$dkms_entries" ]; then
        info "Removing gigamate_acpi from DKMS (needs sudo)..."
        for entry in $dkms_entries; do
            sudo dkms remove "$entry" --all 2>/dev/null || true
        done
    fi
fi
# Remove DKMS build sources (left in /usr/src regardless of dkms state).
if compgen -G "/usr/src/gigamate_acpi-*" > /dev/null; then
    info "Removing DKMS sources from /usr/src (needs sudo)..."
    sudo rm -rf /usr/src/gigamate_acpi-* 2>/dev/null || true
fi

# Remove any installed module files for every kernel (manual builds too).
MODULE_FILES="$(find /lib/modules -name 'gigamate_acpi.ko*' 2>/dev/null || true)"
if [ -n "$MODULE_FILES" ]; then
    echo "$MODULE_FILES" | while IFS= read -r mod; do
        [ -n "$mod" ] && sudo rm -f "$mod"
    done
    sudo depmod -a 2>/dev/null || true
    info "Removed kernel module file(s)."
fi

# Remove auto-load config
LOAD_CONF="/etc/modules-load.d/gigamate_acpi.conf"
if [ -f "$LOAD_CONF" ]; then
    sudo rm -f "$LOAD_CONF"
    info "Removed auto-load config: $LOAD_CONF"
fi

# --- Remove udev rule ---
header "udev rule"

rules_removed=false
for rule in \
    /etc/udev/rules.d/70-gigamate.rules \
    /etc/udev/rules.d/99-gigamate.rules \
    /etc/udev/rules.d/99-gigabyte-keyboard-rgb.rules; do
    if [ -f "$rule" ]; then
        sudo rm -f "$rule"
        info "Removed udev rule ($(basename "$rule"))."
        rules_removed=true
    fi
done
if [ "$rules_removed" = true ]; then
    sudo udevadm control --reload-rules 2>/dev/null || true
    info "udev rule removed."
fi

if [ -f /etc/udev/rules.d/99-gigamate-smartshift.rules ]; then
    sudo rm -f /etc/udev/rules.d/99-gigamate-smartshift.rules
    sudo udevadm control --reload-rules 2>/dev/null || true
    info "Removed SmartShift udev rule."
fi

if [ -f /etc/udev/rules.d/99-gigamate-dgpu-ac.rules ]; then
    sudo rm -f /etc/udev/rules.d/99-gigamate-dgpu-ac.rules
    sudo udevadm control --reload-rules 2>/dev/null || true
    info "Removed dGPU AC event udev rule."
fi

# --- Remove dGPU power-gate helper + polkit policy ---
if [ -f /run/gigamate-dgpu-gate.json ] && grep -q '"gated": *true' /run/gigamate-dgpu-gate.json 2>/dev/null; then
    warn "dGPU appears currently gated off — switch to Optimus ('gigamate gpu mode optimus') or reboot after uninstall."
fi
if [ -x /usr/lib/gigamate/gigamate-dgpu-gate ]; then
    info "Removing dGPU power-gate helper (needs sudo)..."
    sudo rm -f /usr/lib/gigamate/gigamate-dgpu-gate
    info "dGPU power-gate helper removed."
fi
if [ -f /etc/polkit-1/rules.d/50-gigamate-dgpu-gate.rules ]; then
    sudo rm -f /etc/polkit-1/rules.d/50-gigamate-dgpu-gate.rules
    info "dGPU power-gate polkit rule removed."
fi
if [ -f /usr/share/polkit-1/actions/org.gigamate.dgpu-gate.policy ]; then
    sudo rm -f /usr/share/polkit-1/actions/org.gigamate.dgpu-gate.policy
    info "dGPU power-gate polkit action removed."
fi

# --- Remove ACPI driver repair helper + polkit policy ---
if [ -x /usr/lib/gigamate/gigamate-repair ]; then
    info "Removing ACPI driver repair helper (needs sudo)..."
    sudo rm -f /usr/lib/gigamate/gigamate-repair
    info "ACPI driver repair helper removed."
fi
if [ -f /etc/polkit-1/rules.d/50-gigamate-repair.rules ]; then
    sudo rm -f /etc/polkit-1/rules.d/50-gigamate-repair.rules
    info "ACPI repair polkit rule removed."
fi
if [ -f /usr/share/polkit-1/actions/org.gigamate.repair.policy ]; then
    sudo rm -f /usr/share/polkit-1/actions/org.gigamate.repair.policy
    info "ACPI repair polkit action removed."
fi

# --- Remove polkit rule ---
if [ -f /etc/polkit-1/rules.d/50-gigamate-powerd.rules ]; then
    info "Removing polkit rule (needs sudo)..."
    sudo rm -f /etc/polkit-1/rules.d/50-gigamate-powerd.rules
    info "polkit rule removed."
fi

# --- Remove dGPU undervolt helper + polkit policy ---
if [ -x /usr/lib/gigamate/gigamate-dgpu-nvml ]; then
    info "Clearing dGPU undervolt to stock (best effort)..."
    sudo /usr/lib/gigamate/gigamate-dgpu-nvml clear 2>/dev/null || true
    info "Removing dGPU undervolt helper (needs sudo)..."
    sudo rm -f /usr/lib/gigamate/gigamate-dgpu-nvml
    info "dGPU undervolt helper removed."
fi
[ -d /usr/lib/gigamate ] && sudo rmdir /usr/lib/gigamate 2>/dev/null || true
if [ -f /etc/polkit-1/rules.d/50-gigamate-dgpu.rules ]; then
    sudo rm -f /etc/polkit-1/rules.d/50-gigamate-dgpu.rules
    info "dGPU polkit rule removed."
fi
if [ -f /usr/share/polkit-1/actions/org.gigamate.dgpu.policy ]; then
    sudo rm -f /usr/share/polkit-1/actions/org.gigamate.dgpu.policy
    info "dGPU polkit action removed."
fi

# --- Remove telemetry helper + polkit policy ---
if [ -e /usr/lib/gigamate/gigamate-telemetry ]; then
    info "Removing telemetry helper (needs sudo)..."
    sudo rm -f /usr/lib/gigamate/gigamate-telemetry
    info "Telemetry helper removed."
fi
[ -d /usr/lib/gigamate ] && sudo rmdir /usr/lib/gigamate 2>/dev/null || true
if [ -f /usr/share/polkit-1/actions/org.gigamate.telemetry.policy ]; then
    sudo rm -f /usr/share/polkit-1/actions/org.gigamate.telemetry.policy
    info "Telemetry polkit action removed."
fi

# --- GPU power (nvidia-powerd) ---
# install.sh enables nvidia-powerd on Gigabyte + NVIDIA laptops for Dynamic
# Boost. We deliberately leave it enabled on uninstall (it benefits GPU
# performance), but surface it so the change is not silent.
if command -v systemctl &>/dev/null && systemctl is-enabled nvidia-powerd.service &>/dev/null; then
    header "GPU power"
    info "nvidia-powerd.service is still enabled (Dynamic Boost)."
    info "GigaMate leaves it enabled because it improves GPU performance."
    warn "To disable it: sudo systemctl disable --now nvidia-powerd.service"
fi

# --- Remove Rust binaries ---
header "Rust binaries"

for bin_path in /usr/bin/gigamate /usr/bin/gigamate-core /usr/bin/gigamate-center; do
    if [ -e "$bin_path" ] || [ -L "$bin_path" ]; then
        info "Removing $bin_path (needs sudo)..."
        sudo rm -f "$bin_path"
        info "Removed: $bin_path"
    fi
done

# --- Uninstall Python package ---
header "Python package"

info "Uninstalling gigamate..."

# pip --user installs need --break-system-packages on PEP 668 distros
# (Arch, recent Debian/Ubuntu); without it pip refuses and the package
# silently survives. Remove both the pip and pipx installs if present.
_uninstall_pkg() {
    pip uninstall -y --break-system-packages "$1" 2>/dev/null || \
    pip uninstall -y "$1" 2>/dev/null || true
    pipx uninstall "$1" >/dev/null 2>&1 || true
}

_uninstall_pkg gigamate
_uninstall_pkg gigabyte-keyboard-rgb

# pip does not track generated __pycache__ files, so an empty package dir can
# survive and make `import gigamate` succeed as a namespace package (breaking
# version detection). Remove any leftover tree/dist-info explicitly.
for leftover in "${HOME}/.local/lib"/python*/site-packages/gigamate \
                "${HOME}/.local/lib"/python*/site-packages/gigamate-*.dist-info; do
    if [ -e "$leftover" ]; then
        rm -rf "$leftover"
        info "Removed leftover: $leftover"
    fi
done

# --- Remove desktop entry and icon ---
header "Desktop entry and icon"

DESKTOP_FILE="${XDG_DATA_HOME:-$HOME/.local/share}/applications/gigamate.desktop"
CENTER_DESKTOP_FILE="${XDG_DATA_HOME:-$HOME/.local/share}/applications/gigamate-center.desktop"
ICON_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"
OLD_DESKTOP="${XDG_DATA_HOME:-$HOME/.local/share}/applications/gigabyte-keyboard-rgb-tray.desktop"
OLD_ICON="${ICON_DIR}/gigabyte-keyboard-rgb.svg"

_remove_file() {
    if [ -e "$1" ]; then
        rm -f "$1" 2>/dev/null && info "Removed: $1"
    fi
}

_remove_file "$DESKTOP_FILE"
_remove_file "$CENTER_DESKTOP_FILE"
if compgen -G "$ICON_DIR/gigamate*.svg" > /dev/null; then
    rm -f "$ICON_DIR"/gigamate*.svg 2>/dev/null && info "Removed gigamate icons"
fi
_remove_file "$ICON_DIR/checkbox-checked.svg"
_remove_file "$OLD_DESKTOP"
_remove_file "$OLD_ICON"

if command -v gtk-update-icon-cache &>/dev/null; then
    gtk-update-icon-cache -f "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor" 2>/dev/null || true
fi
if command -v update-desktop-database &>/dev/null; then
    update-desktop-database "${XDG_DATA_HOME:-$HOME/.local/share}/applications" 2>/dev/null || true
fi

# --- Config cleanup ---
header "Configuration"

CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/gigamate"
OLD_CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/gigabyte-keyboard-rgb"

echo
info "Uninstall complete."
echo
if [ "$KEEP_CONFIG" = true ]; then
    info "Preserving configuration (--keep-config): ${CONFIG_DIR}/"
else
    info "Configuration files left at:"
    info "  ${CONFIG_DIR}/"
    info "  ${OLD_CONFIG_DIR}/ (old, if migrated)"
    echo
    warn "To remove configuration, run:"
    warn "  rm -r ${CONFIG_DIR}"
    warn "  rm -r ${OLD_CONFIG_DIR}"
fi
echo
