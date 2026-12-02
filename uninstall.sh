$()$(
  bash
  #!/usr/bin/env bash
  set -euo pipefail

  # GigaMate uninstaller
  #
  # This script removes files and system integration installed by GigaMate.
  # It intentionally keeps user configuration unless the user removes it
  # manually, or explicitly chooses to do so outside this script.
  #
  # The cleanup is hardware-aware where necessary, but does not depend on
  # a specific laptop model. Components that are not installed are skipped.

  NAME="gigamate"
  KEEP_CONFIG=false

  COLOUR_GREEN='\033[0;32m'
  COLOUR_YELLOW='\033[1;33m'
  COLOUR_RED='\033[0;31m'
  COLOUR_RESET='\033[0m'

  info() {
    echo -e "${COLOUR_GREEN}[INFO]${COLOUR_RESET} $*"
  }

  warn() {
    echo -e "${COLOUR_YELLOW}[WARN]${COLOUR_RESET} $*"
  }

  header() {
    echo -e "\n[ $* ]\n"
  }

  usage() {
    echo "Usage: uninstall.sh [--keep-config] [-h|--help]"
    echo "  --keep-config  Keep ~/.config/gigamate/ intact without prompting"
    echo "  -h, --help     Show this help message and exit"
  }

  # ---------------------------------------------------------------------------
  # Argument parsing
  # ---------------------------------------------------------------------------

  while [ $# -gt 0 ]; do
    case "$1" in
    --keep-config)
      KEEP_CONFIG=true
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      warn "Unknown option: $1"
      usage >&2
      exit 2
      ;;
    esac
  done

  # ---------------------------------------------------------------------------
  # Systemd user services
  #
  # GigaMate installs a user service for the tray application and may also
  # install a separate service for dGPU monitoring/undervolting.
  #
  # The old Gigabyte keyboard RGB service is removed as a migration cleanup.
  # ---------------------------------------------------------------------------

  header "Systemd user services"

  info "Stopping and disabling gigamate.service..."
  systemctl --user disable --now gigamate.service 2>/dev/null || true

  SERVICE="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigamate.service"

  if [ -f "$SERVICE" ]; then
    rm -f "$SERVICE"
    info "Removed: $SERVICE"
  fi

  # dGPU monitoring / undervolt watcher.
  DGPU_SERVICE="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigamate-dgpu.service"

  systemctl --user disable --now gigamate-dgpu.service 2>/dev/null || true

  if [ -f "$DGPU_SERVICE" ]; then
    rm -f "$DGPU_SERVICE"
    info "Removed: $DGPU_SERVICE"
  fi

  # Remove the previous service name used by older GigaMate releases.
  OLD_SERVICE="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigabyte-keyboard-rgb.service"

  if [ -f "$OLD_SERVICE" ]; then
    systemctl --user disable --now gigabyte-keyboard-rgb.service 2>/dev/null || true
    rm -f "$OLD_SERVICE"
    info "Removed old service: $OLD_SERVICE"
  fi

  systemctl --user daemon-reload 2>/dev/null || true

  # ---------------------------------------------------------------------------
  # GigaMate ACPI kernel module
  #
  # Remove the module from the running kernel, then remove its DKMS registration,
  # source tree, manually installed .ko files, and automatic-load configuration.
  # ---------------------------------------------------------------------------

  header "Kernel module"

  # Do not use:
  #
  #   grep ... /proc/modules | grep -q ...
  #
  # with pipefail. grep -q can terminate the producer early, causing a SIGPIPE
  # and a false failure status.
  #
  # Reading /proc/modules directly avoids that problem.
  if grep -q '^gigamate_acpi ' /proc/modules 2>/dev/null; then
    info "Unloading gigamate_acpi kernel module (needs sudo)..."

    # modprobe -r may fail when the module was built for another kernel.
    # rmmod can still remove the currently loaded module by name.
    sudo modprobe -r gigamate_acpi 2>/dev/null ||
      sudo rmmod gigamate_acpi 2>/dev/null || true
  fi

  # Remove every DKMS registration for gigamate_acpi.
  if command -v dkms &>/dev/null; then
    dkms_entries="$(
      dkms status 2>/dev/null |
        awk -F, '/^gigamate_acpi/{print $1}' |
        sort -u || true
    )"

    if [ -n "$dkms_entries" ]; then
      info "Removing gigamate_acpi from DKMS (needs sudo)..."

      while IFS= read -r entry; do
        [ -n "$entry" ] || continue
        sudo dkms remove "$entry" --all 2>/dev/null || true
      done <<<"$dkms_entries"
    fi
  fi

  # DKMS can leave source trees behind even after the registration is removed.
  if compgen -G "/usr/src/gigamate_acpi-*" >/dev/null; then
    info "Removing DKMS sources from /usr/src (needs sudo)..."
    sudo rm -rf /usr/src/gigamate_acpi-* 2>/dev/null || true
  fi

  # Remove manually installed module files for every installed kernel.
  MODULE_FILES="$(
    find /lib/modules -name 'gigamate_acpi.ko*' 2>/dev/null || true
  )"

  if [ -n "$MODULE_FILES" ]; then
    while IFS= read -r mod; do
      [ -n "$mod" ] || continue
      sudo rm -f "$mod"
    done <<<"$MODULE_FILES"

    sudo depmod -a 2>/dev/null || true
    info "Removed kernel module file(s)."
  fi

  # Remove automatic module loading configuration.
  LOAD_CONF="/etc/modules-load.d/gigamate_acpi.conf"

  if [ -f "$LOAD_CONF" ]; then
    sudo rm -f "$LOAD_CONF"
    info "Removed auto-load config: $LOAD_CONF"
  fi

  # ---------------------------------------------------------------------------
  # udev rules
  #
  # Remove current and legacy GigaMate/Gigabyte rules. These may control
  # keyboard access, SmartShift behaviour, or AC adapter events.
  # ---------------------------------------------------------------------------

  header "udev rules"

  rules_removed=false

  for rule in \
    /etc/udev/rules.d/70-gigamate.rules \
    /etc/udev/rules.d/99-gigamate.rules \
    /etc/udev/rules.d/99-gigabyte-keyboard-rgb.rules; do
    if [ -f "$rule" ]; then
      sudo rm -f "$rule"
      info "Removed udev rule: $rule"
      rules_removed=true
    fi
  done

  if [ "$rules_removed" = true ]; then
    sudo udevadm control --reload-rules 2>/dev/null || true
    info "udev rules reloaded."
  fi

  # AMD SmartShift rule.
  SMARTSHIFT_RULE="/etc/udev/rules.d/99-gigamate-smartshift.rules"

  if [ -f "$SMARTSHIFT_RULE" ]; then
    sudo rm -f "$SMARTSHIFT_RULE"
    sudo udevadm control --reload-rules 2>/dev/null || true
    info "Removed SmartShift udev rule."
  fi

  # dGPU AC adapter event rule.
  DGPU_AC_RULE="/etc/udev/rules.d/99-gigamate-dgpu-ac.rules"

  if [ -f "$DGPU_AC_RULE" ]; then
    sudo rm -f "$DGPU_AC_RULE"
    sudo udevadm control --reload-rules 2>/dev/null || true
    info "Removed dGPU AC event udev rule."
  fi

  # ---------------------------------------------------------------------------
  # dGPU power-gate helper
  #
  # This helper can power-gate the discrete GPU. If the GPU is currently gated,
  # warn the user before removing the helper so they know a reboot or manual
  # power-state restoration may be required.
  # ---------------------------------------------------------------------------

  header "dGPU power-gate"

  DGPU_STATE="/run/gigamate-dgpu-gate.json"

  if [ -f "$DGPU_STATE" ] &&
    grep -q '"gated": *true' "$DGPU_STATE" 2>/dev/null; then
    warn "dGPU appears currently gated off."
    warn "Switch to Optimus ('gigamate gpu power optimus') or reboot after uninstall."
  fi

  DGPU_GATE="/usr/lib/gigamate/gigamate-dgpu-gate"

  if [ -x "$DGPU_GATE" ]; then
    info "Removing dGPU power-gate helper (needs sudo)..."
    sudo rm -f "$DGPU_GATE"
    info "Removed dGPU power-gate helper."
  fi

  DGPU_GATE_RULE="/etc/polkit-1/rules.d/50-gigamate-dgpu-gate.rules"

  if [ -f "$DGPU_GATE_RULE" ]; then
    sudo rm -f "$DGPU_GATE_RULE"
    info "Removed dGPU power-gate polkit rule."
  fi

  DGPU_GATE_POLICY="/usr/share/polkit-1/actions/org.gigamate.dgpu-gate.policy"

  if [ -f "$DGPU_GATE_POLICY" ]; then
    sudo rm -f "$DGPU_GATE_POLICY"
    info "Removed dGPU power-gate polkit action."
  fi

  # ---------------------------------------------------------------------------
  # ACPI repair helper
  #
  # GigaMate may install a privileged helper used to recover/load the ACPI
  # interface when the kernel module is present but not currently loaded.
  # ---------------------------------------------------------------------------

  header "ACPI repair helper"

  ACPI_REPAIR="/usr/lib/gigamate/gigamate-repair"

  if [ -x "$ACPI_REPAIR" ]; then
    info "Removing ACPI driver repair helper (needs sudo)..."
    sudo rm -f "$ACPI_REPAIR"
    info "Removed ACPI driver repair helper."
  fi

  ACPI_REPAIR_RULE="/etc/polkit-1/rules.d/50-gigamate-repair.rules"

  if [ -f "$ACPI_REPAIR_RULE" ]; then
    sudo rm -f "$ACPI_REPAIR_RULE"
    info "Removed ACPI repair polkit rule."
  fi

  ACPI_REPAIR_POLICY="/usr/share/polkit-1/actions/org.gigamate.repair.policy"

  if [ -f "$ACPI_REPAIR_POLICY" ]; then
    sudo rm -f "$ACPI_REPAIR_POLICY"
    info "Removed ACPI repair polkit action."
  fi

  # ---------------------------------------------------------------------------
  # GigaMate power-management polkit rule
  # ---------------------------------------------------------------------------

  header "Power-management polkit"

  POWERD_RULE="/etc/polkit-1/rules.d/50-gigamate-powerd.rules"

  if [ -f "$POWERD_RULE" ]; then
    info "Removing power-management polkit rule (needs sudo)..."
    sudo rm -f "$POWERD_RULE"
    info "Removed power-management polkit rule."
  fi

  # ---------------------------------------------------------------------------
  # dGPU undervolt helper
  #
  # Before removing the helper, attempt to restore the GPU to stock voltage.
  # Failure is deliberately ignored because the GPU may currently be powered
  # off, unavailable, or running without the NVIDIA driver.
  # ---------------------------------------------------------------------------

  header "dGPU undervolt"

  DGPU_NVML="/usr/lib/gigamate/gigamate-dgpu-nvml"

  if [ -x "$DGPU_NVML" ]; then
    info "Clearing dGPU undervolt to stock (best effort)..."

    sudo "$DGPU_NVML" clear 2>/dev/null || true

    info "Removing dGPU undervolt helper (needs sudo)..."
    sudo rm -f "$DGPU_NVML"
    info "Removed dGPU undervolt helper."
  fi

  DGPU_RULE="/etc/polkit-1/rules.d/50-gigamate-dgpu.rules"

  if [ -f "$DGPU_RULE" ]; then
    sudo rm -f "$DGPU_RULE"
    info "Removed dGPU polkit rule."
  fi

  DGPU_POLICY="/usr/share/polkit-1/actions/org.gigamate.dgpu.policy"

  if [ -f "$DGPU_POLICY" ]; then
    sudo rm -f "$DGPU_POLICY"
    info "Removed dGPU polkit action."
  fi

  # Remove the directory only when it is empty.
  if [ -d /usr/lib/gigamate ]; then
    sudo rmdir /usr/lib/gigamate 2>/dev/null || true
  fi

  # ---------------------------------------------------------------------------
  # NVIDIA power management
  #
  # GigaMate enables nvidia-powerd on supported Gigabyte + NVIDIA systems to
  # provide Dynamic Boost support.
  #
  # We intentionally do NOT disable it here. nvidia-powerd is an independent
  # NVIDIA service and may have been enabled by the user or another package.
  # Leaving it enabled avoids changing unrelated system configuration.
  # ---------------------------------------------------------------------------

  header "GPU power"

  if command -v systemctl &>/dev/null &&
    systemctl is-enabled nvidia-powerd.service &>/dev/null; then
    info "nvidia-powerd.service is still enabled (Dynamic Boost)."
    info "GigaMate leaves it enabled because it is an independent NVIDIA service."
    warn "To disable it manually:"
    warn "  sudo systemctl disable --now nvidia-powerd.service"
  fi

  # ---------------------------------------------------------------------------
  # Python package
  #
  # Support both normal pip installations and pipx installations.
  # --break-system-packages is attempted first for PEP 668 environments.
  # ---------------------------------------------------------------------------

  header "Python package"

  info "Uninstalling GigaMate Python package..."

  _uninstall_pkg() {
    local package="$1"

    if command -v pip &>/dev/null; then
      pip uninstall -y --break-system-packages "$package" 2>/dev/null ||
        pip uninstall -y "$package" 2>/dev/null || true
    fi

    if command -v pipx &>/dev/null; then
      pipx uninstall "$package" >/dev/null 2>&1 || true
    fi
  }

  _uninstall_pkg gigamate
  _uninstall_pkg gigabyte-keyboard-rgb

  # pip does not necessarily remove generated __pycache__ files.
  # Remove leftover package directories and dist-info metadata so an empty
  # namespace package cannot make
)import gigamate$(
  appear to succeed.
  for leftover in \
    "${HOME}/.local/lib"/python*/site-packages/gigamate \
    "${HOME}/.local/lib"/python*/site-packages/gigamate-*.dist-info; do
    if [ -e "$leftover" ]; then
      rm -rf "$leftover"
      info "Removed leftover: $leftover"
    fi
  done

  # ---------------------------------------------------------------------------
  # Desktop integration
  # ---------------------------------------------------------------------------

  header "Desktop entry and icon"

  DESKTOP_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
  ICON_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"

  DESKTOP_FILE="$DESKTOP_DIR/gigamate.desktop"
  CENTER_DESKTOP_FILE="$DESKTOP_DIR/gigamate-center.desktop"

  # Legacy desktop integration.
  OLD_DESKTOP="$DESKTOP_DIR/gigabyte-keyboard-rgb-tray.desktop"
  OLD_ICON="$ICON_DIR/gigabyte-keyboard-rgb.svg"

  _remove_file() {
    if [ -e "$1" ]; then
      rm -f "$1" 2>/dev/null && info "Removed: $1"
    fi
  }

  _remove_file "$DESKTOP_FILE"
  _remove_file "$CENTER_DESKTOP_FILE"

  # Remove all GigaMate-generated SVG icons.
  if compgen -G "$ICON_DIR/gigamate*.svg" >/dev/null; then
    rm -f "$ICON_DIR"/gigamate*.svg 2>/dev/null || true
    info "Removed GigaMate icons."
  fi

  # Legacy icon generated by older releases.
  _remove_file "$ICON_DIR/checkbox-checked.svg"
  _remove_file "$OLD_DESKTOP"
  _remove_file "$OLD_ICON"

  # Refresh desktop/icon caches when the corresponding tools are available.
  if command -v gtk-update-icon-cache &>/dev/null; then
    gtk-update-icon-cache \
      -f "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor" \
      2>/dev/null || true
  fi

  if command -v update-desktop-database &>/dev/null; then
    update-desktop-database "$DESKTOP_DIR" 2>/dev/null || true
  fi

  # ---------------------------------------------------------------------------
  # Configuration
  #
  # User configuration is deliberately NOT deleted automatically.
  # This prevents an uninstall/reinstall cycle from destroying profiles,
  # RGB settings, GPU settings, or other user preferences.
  # ---------------------------------------------------------------------------

  header "Configuration"

  CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/gigamate"
  OLD_CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/gigabyte-keyboard-rgb"

  echo

  if [ "$KEEP_CONFIG" = true ]; then
    info "Preserving configuration (--keep-config):"
    info "  $CONFIG_DIR"
  else
    info "Configuration files were preserved:"
    info "  $CONFIG_DIR"
    info "  $OLD_CONFIG_DIR (old, if migrated)"
    echo
    warn "To remove configuration manually:"
    warn "  rm -rf \"$CONFIG_DIR\""
    warn "  rm -rf \"$OLD_CONFIG_DIR\""
  fi

  # ---------------------------------------------------------------------------
  # Final status
  # ---------------------------------------------------------------------------

  echo
  info "GigaMate uninstall complete."
  echo
)$()
