#!/usr/bin/env bash
# Canonical FHS staging script for GigaMate native packages (deb, rpm, pacman).
# Usage: packaging/stage.sh <version> <out-dir>
set -euo pipefail

usage() {
    echo "Usage: $0 <version> <out-dir>" >&2
}

if [[ $# -ne 2 ]]; then
    usage
    exit 2
fi

VERSION="$1"
OUT_DIR="$2"

if [[ -z "$VERSION" ]]; then
    echo "Error: <version> must be non-empty" >&2
    usage
    exit 2
fi

if [[ ! "$VERSION" =~ ^[A-Za-z0-9._~+-]+$ ]]; then
    echo "Error: invalid <version>: '$VERSION'" >&2
    usage
    exit 2
fi

if [[ -z "$OUT_DIR" ]]; then
    echo "Error: <out-dir> must be non-empty" >&2
    usage
    exit 2
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="$OUT_DIR/app"
DKMS="$OUT_DIR/dkms"

rm -rf "$APP" "$DKMS"
mkdir -p "$APP" "$DKMS"

# ---------------------------------------------------------------------------
# App tree (<out-dir>/app)
# ---------------------------------------------------------------------------

# 1. Rust CLI, GPUI Center, unified core daemon, and privileged helpers
# Build online by default so a cold checkout can fetch crates; set
# CARGO_OFFLINE=1 to force a fully offline (pre-populated) build.
RUST_TARGET="$(mktemp -d)"
trap 'rm -rf "$RUST_TARGET"' EXIT
CARGO_ARGS=(build --release)
if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
    CARGO_ARGS+=(--offline)
fi
CARGO_ARGS+=(--workspace --manifest-path rust/Cargo.toml --target-dir "$RUST_TARGET")
( cd "$REPO_ROOT" && GIGAMATE_VERSION="$VERSION" cargo "${CARGO_ARGS[@]}" >/dev/null )
for helper in gigamate-dgpu-gate gigamate-dgpu-nvml gigamate-repair gigamate-telemetry; do
    install -Dm0755 "$RUST_TARGET/release/$helper" "$APP/usr/lib/gigamate/$helper"
done
install -Dm0755 "$RUST_TARGET/release/gigamate" "$APP/usr/bin/gigamate"
install -Dm0755 "$RUST_TARGET/release/gigamate-center" "$APP/usr/bin/gigamate-center"
install -Dm0755 "$RUST_TARGET/release/gigamate-core" "$APP/usr/bin/gigamate-core"
install -Dm0755 "$RUST_TARGET/release/gigamate-powerd" "$APP/usr/lib/gigamate/gigamate-powerd"

# 4. Systemd user unit (unified gigamate-core daemon)
mkdir -p "$APP/usr/lib/systemd/user"
sed 's|^ExecStart=.*|ExecStart=/usr/bin/gigamate-core|' \
    "$REPO_ROOT/data/gigamate.service" \
    > "$APP/usr/lib/systemd/user/gigamate.service"
chmod 0644 "$APP/usr/lib/systemd/user/gigamate.service"

# 5. Systemd user preset & system shutdown/sleep units
install -Dm0644 "$REPO_ROOT/data/90-gigamate.preset" \
    "$APP/usr/lib/systemd/user-preset/90-gigamate.preset"
install -Dm0644 "$REPO_ROOT/data/gigamate-dgpu-shutdown.service" \
    "$APP/usr/lib/systemd/system/gigamate-dgpu-shutdown.service"
install -Dm0644 "$REPO_ROOT/data/gigamate-dgpu-sleep.service" \
    "$APP/usr/lib/systemd/system/gigamate-dgpu-sleep.service"
install -Dm0644 "$REPO_ROOT/data/gigamate-powerd.service" \
    "$APP/usr/lib/systemd/system/gigamate-powerd.service"

# 6. Udev rules
for rule in 70-gigamate.rules 99-gigamate-dgpu-ac.rules 99-gigamate-smartshift.rules 99-gigamate-power-events.rules; do
    install -Dm0644 "$REPO_ROOT/data/$rule" "$APP/usr/lib/udev/rules.d/$rule"
done

# 7. Polkit actions
for policy in org.gigamate.dgpu.policy org.gigamate.dgpu-gate.policy org.gigamate.repair.policy org.gigamate.telemetry.policy; do
    install -Dm0644 "$REPO_ROOT/data/$policy" "$APP/usr/share/polkit-1/actions/$policy"
done

# 8. Consolidated Polkit rule
install -Dm0644 "$REPO_ROOT/data/50-gigamate.rules" \
    "$APP/usr/share/polkit-1/rules.d/50-gigamate.rules"

# 9. Desktop entries
for desktop in gigamate.desktop gigamate-center.desktop; do
    install -Dm0644 "$REPO_ROOT/data/$desktop" "$APP/usr/share/applications/$desktop"
done

# 10. SVG icons
mkdir -p "$APP/usr/share/icons/hicolor/scalable/apps"
shopt -s nullglob
for svg in "$REPO_ROOT"/data/*.svg; do
    install -Dm0644 "$svg" "$APP/usr/share/icons/hicolor/scalable/apps/$(basename "$svg")"
done
shopt -u nullglob

# 11. D-Bus system policy for the native power engine
install -Dm0644 "$REPO_ROOT/data/org.gigamate.Power1.conf" \
    "$APP/usr/share/dbus-1/system.d/org.gigamate.Power1.conf"

# 12. NetworkManager: hands-off Wi-Fi power save + dispatcher nudge
install -Dm0644 "$REPO_ROOT/data/99-gigamate-wifi-ps.conf" \
    "$APP/usr/lib/NetworkManager/conf.d/99-gigamate-wifi-ps.conf"
install -Dm0755 "$REPO_ROOT/data/99-gigamate-wifi-ps.dispatcher" \
    "$APP/usr/lib/NetworkManager/dispatcher.d/99-gigamate-wifi-ps"

# ---------------------------------------------------------------------------
# DKMS tree (<out-dir>/dkms)
# ---------------------------------------------------------------------------
DKMS_SRC="$DKMS/usr/src/gigamate_acpi-${VERSION}"
install -Dm0644 "$REPO_ROOT/src/gigamate_acpi/gigamate_acpi.c" "$DKMS_SRC/gigamate_acpi.c"
install -Dm0644 "$REPO_ROOT/src/gigamate_acpi/Makefile" "$DKMS_SRC/Makefile"
sed "s|^PACKAGE_VERSION=.*|PACKAGE_VERSION=\"${VERSION}\"|" \
    "$REPO_ROOT/src/gigamate_acpi/dkms.conf" \
    > "$DKMS_SRC/dkms.conf"
chmod 0644 "$DKMS_SRC/dkms.conf"

mkdir -p "$DKMS/usr/lib/modules-load.d"
printf 'gigamate_acpi\n' > "$DKMS/usr/lib/modules-load.d/gigamate_acpi.conf"
chmod 0644 "$DKMS/usr/lib/modules-load.d/gigamate_acpi.conf"
