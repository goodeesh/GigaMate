#!/usr/bin/env bash
set -euo pipefail

NAME="gigamate"
DESCRIPTION="GigaMate — Gigabyte laptop management for Linux"
REPO="goodeesh/GigaMate"
INSTALL_URL="https://raw.githubusercontent.com/${REPO}/main/install.sh"

DO_UPDATE=false
ASSUME_YES=false
REQUESTED_TAG=""
DO_CHECK=false

COLOUR_GREEN='\033[0;32m'
COLOUR_YELLOW='\033[1;33m'
COLOUR_RED='\033[0;31m'
COLOUR_BOLD='\033[1m'
COLOUR_RESET='\033[0m'

info() { echo -e "${COLOUR_GREEN}[INFO]${COLOUR_RESET} $*"; }
warn() { echo -e "${COLOUR_YELLOW}[WARN]${COLOUR_RESET} $*"; }
error() { echo -e "${COLOUR_RED}[ERROR]${COLOUR_RESET} $*"; }
header() { echo -e "\n${COLOUR_BOLD}--- $* ---${COLOUR_RESET}\n"; }

usage() {
  echo "Usage: install.sh [--update] [--yes] [--tag vX.Y.Z] [--check]"
  echo "  --update   Re-install latest tagged release (preserves ~/.config/gigamate)"
  echo "  --yes      Non-interactive (assume yes, for background updates)"
  echo "  --tag TAG  Install a specific tag (default: latest release tag)"
  echo "  --check    Print installed vs latest version and exit"
  echo "Env: GIGAMATE_REF=vX.Y.Z forces a ref (tag or branch)."
}

parse_args() {
  while [ $# -gt 0 ]; do
    case "$1" in
    --update)
      DO_UPDATE=true
      shift
      ;;
    --yes | -y)
      ASSUME_YES=true
      shift
      ;;
    --tag)
      REQUESTED_TAG="${2:-}"
      shift 2
      ;;
    --tag=*)
      REQUESTED_TAG="${1#--tag=}"
      shift
      ;;
    --check)
      DO_CHECK=true
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *) shift ;;
    esac
  done
}

latest_github_tag() {
  local tag=""
  if command -v curl &>/dev/null; then
    # Prefer the latest *stable* release; fall back to the newest tag.
    tag="$(curl -sSL --max-time 10 "https://api.github.com/repos/${REPO}/releases/latest" |
      grep -o '"tag_name": *"v[0-9][^"]*"' | head -1 | cut -d'"' -f4 || true)"
    if [ -z "$tag" ]; then
      tag="$(curl -sSL --max-time 10 "https://api.github.com/repos/${REPO}/tags?per_page=1" |
        grep -o '"name": *"v[0-9][^"]*"' | head -1 | cut -d'"' -f4 || true)"
    fi
  elif command -v python3 &>/dev/null; then
    tag="$(python3 -c "
import json, urllib.request
for url in ('https://api.github.com/repos/${REPO}/releases/latest',
            'https://api.github.com/repos/${REPO}/tags?per_page=1'):
    try:
        r = urllib.request.urlopen(url, timeout=10)
        data = json.load(r)
        name = data.get('tag_name') if isinstance(data, dict) else (data[0]['name'] if data else '')
        if name:
            print(name); break
    except Exception:
        continue
" 2>/dev/null || true)"
  fi
  # Accept stable tags; a prerelease only when it is the explicitly
  # requested tag (never silently picked up for stable users).
  if [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "$tag"
  elif [[ -n "${REQUESTED_TAG:-}" && "$tag" == "$REQUESTED_TAG" && "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+((a|b|rc)[0-9]+)?$ ]]; then
    echo "$tag"
  fi
}

installed_version() {
  if command -v gigamate &>/dev/null; then
    gigamate version 2>/dev/null | grep -oE '[0-9]+\.[0-9]+\.[0-9]+((a|b|rc)[0-9]+)?' | head -1
  elif python3 -c "import gigamate" 2>/dev/null; then
    python3 -c "import gigamate; print(gigamate.__version__)" 2>/dev/null || true
  fi
}

# Version string from the checkout's src/gigamate/__init__.py, if present.
app_version() {
  local init_py="$1"
  [ -f "$init_py" ] || return 0
  python3 -c "
import re, sys
q = chr(34) + chr(39)
pat = r'__version__\s*=\s*[' + q + ']([^' + q + ']+)[' + q + ']'
m = re.search(pat, open(sys.argv[1], encoding='utf-8', errors='replace').read())
print(m.group(1) if m else '')
" "$init_py" 2>/dev/null || true
}

do_check() {
  local installed latest
  installed="$(installed_version || true)"
  latest="$(latest_github_tag || true)"
  echo "Installed: ${installed:-unknown}"
  echo "Latest:    ${latest:-unknown (offline?)}"
}

# When run via `curl .../install.sh | bash` there is no local checkout
# (no src/, no data/). Fetch the requested tag tarball and re-exec from it
# so pipe-install and self-update share one code path.
ensure_checkout() {
  local script_dir="$1"
  if [ -f "$script_dir/src/gigamate_acpi/Makefile" ] &&
    [ -f "$script_dir/data/gigamate.service" ]; then
    return 0
  fi
  if [ "${GIGAMATE_BOOTSTRAPPED:-}" = "1" ]; then
    error "Bootstrapped checkout still missing src/ and data/ — aborting."
    exit 1
  fi
  local ref="${REQUESTED_TAG:-${GIGAMATE_REF:-}}"
  if [ -z "$ref" ]; then
    ref="$(latest_github_tag || true)"
    [ -n "$ref" ] || ref="main"
  fi
  info "No local checkout detected (pipe mode) — fetching ${REPO} @ ${ref}..."
  local tmpdir tarball top
  tmpdir="$(mktemp -d)"
  tarball="$tmpdir/gigamate.tar.gz"
  local url
  if [[ "$ref" =~ ^v[0-9]+\.[0-9]+\.[0-9]+((a|b|rc)[0-9]+)?$ ]]; then
    url="https://codeload.github.com/${REPO}/tar.gz/refs/tags/${ref}"
  else
    url="https://codeload.github.com/${REPO}/tar.gz/refs/heads/${ref}"
  fi
  if ! curl -fL --proto "=https" --max-time 60 -o "$tarball" "$url"; then
    if [[ ! "$ref" =~ ^v[0-9]+\.[0-9]+\.[0-9]+((a|b|rc)[0-9]+)?$ ]]; then
      url="https://github.com/${REPO}/archive/refs/heads/${ref}.tar.gz"
      curl -fL --proto "=https" --max-time 60 -o "$tarball" "$url" || {
        error "Download failed: $url"
        exit 1
      }
    else
      error "Download failed: $url"
      exit 1
    fi
  fi

  # Best-effort integrity check against the release-published checksum.
  if [[ "$ref" =~ ^v[0-9]+\.[0-9]+\.[0-9]+((a|b|rc)[0-9]+)?$ ]]; then
    local tarball_sha_url="https://github.com/${REPO}/releases/download/${ref}/gigamate.tar.gz.sha256"
    if curl -fL --proto "=https" --max-time 30 -o "$tmpdir/gigamate.tar.gz.sha256" "$tarball_sha_url" 2>/dev/null; then
      local expected actual
      expected="$(cut -d ' ' -f1 "$tmpdir/gigamate.tar.gz.sha256" | head -n1)"
      actual="$(sha256sum "$tarball" | cut -d ' ' -f1)"
      if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
        error "Tarball checksum verification FAILED"
        exit 1
      fi
      info "Verified tarball checksum."
    else
      warn "No tarball checksum available; proceeding unverified."
    fi
  fi
  tar -xzf "$tarball" -C "$tmpdir" || {
    error "Extract failed"
    exit 1
  }
  top="$(find "$tmpdir" -maxdepth 1 -name 'GigaMate-*' | head -1)"
  if [ -z "$top" ] || [ ! -f "$top/install.sh" ]; then
    error "Fetched archive has no install.sh — aborting."
    exit 1
  fi
  info "Re-executing from $top ..."
  local args=()
  $DO_UPDATE && args+=(--update)
  $ASSUME_YES && args+=(--yes)
  [ -n "$REQUESTED_TAG" ] && args+=(--tag "$REQUESTED_TAG")
  $DO_CHECK && args+=(--check)
  export GIGAMATE_BOOTSTRAPPED=1
  exec bash "$top/install.sh" "${args[@]}"
}

# --- Detect distro ---
detect_distro() {
  if [ -f /etc/os-release ]; then
    . /etc/os-release
    ID_LIKE="${ID_LIKE:-$ID}"
    # ID_LIKE may list multiple tokens (e.g. "ubuntu debian"); use the first.
    echo "$ID_LIKE" | tr '[:upper:]' '[:lower:]' | awk '{print $1}'
  elif command -v pacman &>/dev/null; then
    echo "arch"
  elif command -v apt &>/dev/null; then
    echo "debian"
  elif command -v dnf &>/dev/null; then
    echo "fedora"
  elif command -v zypper &>/dev/null; then
    echo "suse"
  else
    echo "unknown"
  fi
}

# --- Map running kernel to the matching Arch-family headers package ---
arch_headers_pkg() {
  local kr
  kr="$(uname -r)"
  case "$kr" in
  *cachyos-lts*) echo "linux-cachyos-lts-headers" ;;
  *cachyos-bore*) echo "linux-cachyos-bore-headers" ;;
  *cachyos*) echo "linux-cachyos-headers" ;;
  *zen*) echo "linux-zen-headers" ;;
  *hardened*) echo "linux-hardened-headers" ;;
  *lts*) echo "linux-lts-headers" ;;
  *) echo "linux-headers" ;;
  esac
}

# --- Install system dependencies ---
install_system_deps() {
  local distro
  distro=$(detect_distro)
  info "Detected distro: $distro"

  header "Installing system dependencies"

  case "$distro" in
  arch | archlinux | endeavouros | cachyos)
    info "Installing: python-pyqt6 python-gobject dkms python-evdev python-pip base-devel"
    sudo pacman -S --needed ${ASSUME_YES:+--noconfirm} python-gobject dkms python-evdev python-pip base-devel
    sudo pacman -S --needed ${ASSUME_YES:+--noconfirm} python-pyqt6 2>/dev/null ||
      warn "python-pyqt6 unavailable — GigaMate Tray and Center will use pip PyQt6"
    if [ ! -d "/lib/modules/$(uname -r)/build" ]; then
      local headers_pkg
      headers_pkg="$(arch_headers_pkg)"
      info "Installing kernel headers for $(uname -r): $headers_pkg"
      sudo pacman -S --needed ${ASSUME_YES:+--noconfirm} "$headers_pkg" 2>/dev/null ||
        warn "Could not install $headers_pkg — install headers matching: $(uname -r)"
    else
      info "Kernel headers for $(uname -r) already present."
    fi
    ;;
  debian | ubuntu | pop | mint)
    info "Installing: python3-pyqt6 python3-gi dkms python3-evdev python3-pip build-essential"
    sudo apt update
    sudo apt install -y python3-gi dkms python3-evdev python3-pip build-essential
    sudo apt install -y python3-pyqt6 2>/dev/null ||
      warn "python3-pyqt6 unavailable — GigaMate Tray and Center will use pip PyQt6"
    info "Installing kernel headers..."
    sudo apt install -y linux-headers-$(uname -r) 2>/dev/null || warn "Could not install linux-headers"
    ;;
  fedora | rhel | centos)
    info "Installing: python3-pyqt6 python3-gobject dkms python3-evdev python3-pip"
    sudo dnf install -y python3-gobject dkms python3-evdev python3-pip
    sudo dnf install -y python3-pyqt6 2>/dev/null ||
      warn "python3-pyqt6 unavailable — GigaMate Tray and Center will use pip PyQt6"
    info "Installing kernel headers..."
    sudo dnf install -y kernel-devel 2>/dev/null || warn "Could not install kernel-devel"
    ;;
  suse | opensuse* | sles)
    info "Installing: python3-PyQt6 python3-gobject dkms python3-evdev python3-pip"
    sudo zypper install -y python3-gobject dkms python3-evdev python3-pip
    sudo zypper install -y python3-PyQt6 2>/dev/null ||
      warn "python3-PyQt6 unavailable — GigaMate Tray and Center will use pip PyQt6"
    info "Installing kernel headers..."
    sudo zypper install -y kernel-devel 2>/dev/null || warn "Could not install kernel-devel"
    ;;
  void)
    info "Installing Void Linux dependencies with XBPS..."
    sudo xbps-install -S -y python3 python3-devel python3-pip dkms base-devel git curl

    # Void ships versioned kernel header packages (for example linux6.12-headers).
    # Match the running kernel series instead of assuming a generic package name.
    if [ ! -d "/lib/modules/$(uname -r)/build" ]; then
      local kernel_series headers_pkg
      kernel_series="$(uname -r | cut -d. -f1,2)"
      headers_pkg="linux${kernel_series}-headers"
      info "Installing kernel headers for $(uname -r): $headers_pkg"
      if ! sudo xbps-install -y "$headers_pkg"; then
        warn "Could not install $headers_pkg. Trying the linux-headers metapackage..."
        sudo xbps-install -y linux-headers 2>/dev/null ||
          warn "Could not install matching kernel headers; ACPI module build may be skipped."
      fi
    else
      info "Kernel headers for $(uname -r) already present."
    fi
    ;;
  *)
    warn "Unsupported distro: $distro"
    warn "You must manually install:"
    warn "  - PyQt6 >= 6.4 (for GigaMate System Tray and Center)"
    warn "  - evdev (Python input monitoring, for keyboard idle auto-off)"
    warn "  - Linux kernel headers (for ACPI kernel module)"
    warn "  - Python 3.10+"
    echo
    if [ "$ASSUME_YES" = true ]; then
      info "--yes given, continuing non-interactively."
      return 0
    fi
    read -rp "Continue with pip install anyway? [y/N] " ans || ans=""
    if [[ ! "$ans" =~ ^[yY] ]]; then
      exit 1
    fi
    ;;
  esac
}

# --- Build and install kernel module ---
# Derive the DKMS version from the app release so every release registers a
# distinct module version (dkms add never collides with a prior release).
dkms_registered() {
  # Do not pipe `dkms status` into `grep -q`: grep exits at the first match
  # and SIGPIPEs dkms, so under `set -o pipefail` every registered version
  # reports as absent and install.sh re-runs a doomed `dkms add` ("DKMS
  # tree already contains"). Collect the output first, then match.
  local status_out
  status_out="$(dkms status 2>/dev/null || true)"
  grep -q "^gigamate_acpi/$1[ ,]" <<<"$status_out"
}

# Prune stale gigamate_acpi DKMS registrations (and their /usr/src source
# copies) so the tree does not accumulate one entry per release — every
# kernel update retries all registered versions, and the stale ones abort
# the DKMS hook with "not newer than what is already found". Enumerates the
# DKMS tree itself: `dkms status` hides versions registered but never built.
# Protected: the version being kept, plus any version a live kernel symlink
# still points to (it still owns that kernel's module — B3: never leave a
# kernel uncovered). A symlink for a kernel whose tree is gone protects
# nothing.
dkms_prune_stale_versions() {
  local keep_version="${1:?}"
  local dkms_tree="/var/lib/dkms/gigamate_acpi"
  [ -d "$dkms_tree" ] || return 0

  local protected="$keep_version"
  local link kver owner stale
  for link in "$dkms_tree"/kernel-*; do
    [ -L "$link" ] || continue
    # kernel-<kver>-<arch> -> <version>/<kver>/<arch>
    kver="${link##*/}"
    kver="${kver#kernel-}"
    kver="${kver%-*}"
    [ -d "/lib/modules/$kver" ] || continue
    owner="$(readlink "$link" 2>/dev/null)" || continue
    owner="${owner#"$dkms_tree"/}"
    owner="${owner%%/*}"
    [ -n "$owner" ] || continue
    protected="$protected $owner"
  done

  for stale in $(ls "$dkms_tree" 2>/dev/null); do
    case "$stale" in kernel-*) continue ;; esac
    case " $protected " in *" $stale "*) continue ;; esac
    info "Pruning stale DKMS registration: gigamate_acpi/$stale"
    if sudo dkms remove "gigamate_acpi/$stale" --all; then
      sudo rm -rf "/usr/src/gigamate_acpi-$stale" ||
        warn "Could not remove /usr/src/gigamate_acpi-$stale"
    else
      warn "Could not remove gigamate_acpi/$stale from DKMS; keeping its /usr/src copy."
    fi
  done
}

build_kernel_module() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  local mod_src="$script_dir/src/gigamate_acpi"
  local mod_version
  mod_version="$(grep -E '^PACKAGE_VERSION=' "$mod_src/dkms.conf" | head -1 | cut -d= -f2 | tr -d '"')"
  mod_version="${mod_version:-1.0.0}"
  local app_ver
  app_ver="$(app_version "$script_dir/src/gigamate/__init__.py")"
  mod_version="${app_ver:-$mod_version}"

  header "Building ACPI kernel module"

  if [ ! -f "$mod_src/Makefile" ]; then
    warn "Kernel module source not found at $mod_src — skipping"
    return
  fi

  local running_kver
  running_kver="$(uname -r)"
  local running_headers_found=false
  local any_headers_found=false

  if [ -d "/lib/modules/${running_kver}/build" ]; then
    running_headers_found=true
    any_headers_found=true
  fi

  # Check for any installed kernel headers (e.g. pending reboot into newer kernel)
  for kdir in /lib/modules/*/build; do
    if [ -d "$kdir" ]; then
      any_headers_found=true
      break
    fi
  done

  if [ "$any_headers_found" = false ]; then
    warn "No kernel headers found under /lib/modules/*/build"
    warn "Cannot build kernel module. Fan/power features will be disabled."
    warn "Install kernel headers for your kernel and re-run install.sh to enable them."
    return
  fi

  # Preferred: DKMS (auto-rebuilds on kernel updates). Requires dkms from
  # the distro's official repos — never from AUR.
  if command -v dkms &>/dev/null; then
    info "Using DKMS to build and install the module..."

    # Prepare the source copy under /usr/src with the release version baked
    # in (both dkms.conf and the module's DRIVER_VERSION). The repository
    # copy is left untouched.
    make -C "$mod_src" clean 2>/dev/null || true
    sudo rm -rf "/usr/src/gigamate_acpi-$mod_version"
    sudo cp -r "$mod_src" "/usr/src/gigamate_acpi-$mod_version"
    sudo find "/usr/src/gigamate_acpi-$mod_version" -name '*.o' -o -name '*.ko*' -o -name '*.mod*' -o -name 'Module.symvers' -o -name 'modules.order' | sudo xargs -r rm -f
    sudo sed -i "s/^PACKAGE_VERSION=.*/PACKAGE_VERSION=\"$mod_version\"/" "/usr/src/gigamate_acpi-$mod_version/dkms.conf" 2>/dev/null || true
    sudo sed -i "s/#define DRIVER_VERSION .*/#define DRIVER_VERSION \"$mod_version\"/" "/usr/src/gigamate_acpi-$mod_version/gigamate_acpi.c" 2>/dev/null || true

    # Register the current release if not already present. Never remove a
    # previous release before its replacement has built (B3).
    if ! dkms_registered "$mod_version"; then
      if ! sudo dkms add -m gigamate_acpi -v "$mod_version"; then
        warn "DKMS add failed for $mod_version."
        warn "Fan/power features may be unavailable."
      fi
    fi

    # Build the running kernel first (so it is never left uncovered), then
    # every other kernel with headers present, without duplicates.
    local ordered_kernels=""
    local k
    for k in "$running_kver" $(ls -d /lib/modules/*/build 2>/dev/null | sed 's#/lib/modules/##; s#/build##'); do
      case " $ordered_kernels " in *" $k "*) ;; *) ordered_kernels="$ordered_kernels $k" ;; esac
    done

    local running_built=false
    local kver
    for kver in $ordered_kernels; do
      [ -d "/lib/modules/$kver/build" ] || continue
      info "Building gigamate_acpi for kernel $kver..."
      if sudo dkms build --force -m gigamate_acpi -v "$mod_version" -k "$kver" 2>/dev/null ||
        sudo env CC=clang LLVM=1 dkms build --force -m gigamate_acpi -v "$mod_version" -k "$kver" 2>/dev/null; then
        info "DKMS build succeeded for $kver"
        if sudo dkms install -m gigamate_acpi -v "$mod_version" -k "$kver" --force 2>/dev/null; then
          info "DKMS install succeeded for $kver"
          [ "$kver" = "$running_kver" ] && running_built=true
        else
          warn "DKMS install failed for kernel $kver"
        fi
      else
        warn "DKMS build failed for kernel $kver"
      fi
    done

    # Prune stale release registrations so the DKMS tree does not
    # accumulate one entry per release — every kernel update retries all
    # of them and the old ones abort the DKMS hook ("not newer than what
    # is already found"). Runs even when the running kernel was not
    # rebuilt: versions still covering a live kernel are protected (B3),
    # so pruning can never uncover a kernel.
    dkms_prune_stale_versions "$mod_version"
    if [ "$running_built" != true ]; then
      warn "Module build/install did not succeed for the running kernel ($running_kver)."
      warn "Fan/power features may be unavailable. Install kernel headers and re-run install.sh."
    fi
  else
    warn "dkms not found — falling back to a manual build."
    warn "The module will NOT auto-rebuild after kernel updates."
    warn "Install dkms from your distro's official repos and re-run install.sh."
    if [ "$running_headers_found" = true ]; then
      info "Building gigamate_acpi.ko..."
      make -C "$mod_src" clean 2>/dev/null || true
      if make -C "$mod_src" CC=clang LLVM=1 2>/dev/null; then
        info "Built with clang"
      else
        make -C "$mod_src" || {
          warn "Kernel module build failed."
          warn "Fan/power features will be disabled."
          return
        }
        info "Built with default compiler"
      fi
      sudo make -C "$mod_src" install 2>/dev/null ||
        sudo make -C "$mod_src" CC=clang LLVM=1 install
      sudo depmod -a
    fi
  fi

  if [ "$running_headers_found" = true ]; then
    info "Loading module for running kernel ($running_kver)..."
    sudo modprobe -r gigamate_acpi 2>/dev/null || true
    if ! sudo modprobe gigamate_acpi 2>/dev/null; then
      warn "Module load failed — is this a Gigabyte laptop with AMW0 ACPI?"
    fi
  else
    info "gigamate_acpi installed for installed kernel(s)."
    info "Reboot your laptop to boot into the updated kernel and activate new module features."
  fi

  # Verify the sysfs interface actually appeared with control files
  if [ -f /sys/devices/platform/gigamate_acpi/profile ] || [ -f /sys/devices/platform/gigamate_acpi/fan1_input ]; then
    info "Module loaded, sysfs interface ready: /sys/devices/platform/gigamate_acpi"
    if [ -f /sys/devices/platform/gigamate_acpi/charge_limit ]; then
      info "Battery charge limit supported: /sys/devices/platform/gigamate_acpi/charge_limit"
    fi
  elif [ -d /sys/devices/platform/gigamate_acpi ]; then
    warn "Module loaded but sysfs control files not found."
    warn "Your laptop may not expose the AMW0 ACPI device — fan/power features will not work."
  else
    warn "Module failed to bind to an AMW0 ACPI device — fan/power features will not work."
  fi

  # Secure Boot: DKMS signs the module with its own key, which must be
  # enrolled once or the module will not load after a reboot.
  local sb_enabled=false
  if command -v mokutil &>/dev/null && [[ "$(mokutil --sb-state 2>/dev/null || true)" == *nabled* ]]; then
    sb_enabled=true
  elif [ -f /sys/kernel/security/lockdown ] && grep -q '\[\(integrity\|confidentiality\)\]' /sys/kernel/security/lockdown 2>/dev/null; then
    sb_enabled=true
  fi

  if [ "$sb_enabled" = true ]; then
    warn "Secure Boot appears to be enabled."
    warn "Enroll the DKMS signing key once so the module survives reboot:"
    warn "  sudo mokutil --import /var/lib/dkms/mok.pub"
    warn "Reboot, choose 'Enroll key from disk' in the MOK manager, and select mok.pub."
  fi

  # Auto-load on boot only when the module actually bound to an AMW0 device;
  # otherwise it would fail on every boot on unsupported hardware.
  local load_conf="/etc/modules-load.d/gigamate_acpi.conf"
  if [ -d /sys/devices/platform/gigamate_acpi ]; then
    if [ ! -f "$load_conf" ]; then
      echo "gigamate_acpi" | sudo tee "$load_conf" >/dev/null
      info "Module will auto-load on boot."
    fi
    info "Kernel module installed and bound successfully."
  elif [ -n "$(find "/lib/modules/$(uname -r)" -name 'gigamate_acpi.ko*' -print -quit 2>/dev/null)" ]; then
    info "Kernel module installed."
    warn "Module did not bind to an AMW0 device — this laptop may be unsupported."
    warn "Skipping boot auto-load so modprobe does not fail on every boot."
    [ -f "$load_conf" ] && sudo rm -f "$load_conf" 2>/dev/null || true
  else
    warn "Kernel module was NOT installed for the running kernel."
    warn "Fan/power features will be unavailable until a build succeeds."
  fi
}

# --- Install Python package ---
install_python_pkg() {
  local script_dir distro
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  distro="$(detect_distro)"

  header "Installing Python package"

  if [ "$distro" = "void" ]; then
    # Keep Void's system Python untouched and avoid pipx/pip --user conflicts.
    local venv_dir="$HOME/.local/share/gigamate/venv"
    local venv_python="$venv_dir/bin/python"
    info "Installing GigaMate into an isolated environment: $venv_dir"
    if [ ! -x "$venv_python" ]; then
      python3 -m venv "$venv_dir" || {
        error "Could not create the GigaMate Python environment."
        error "Verify that your Python installation includes the venv module."
        return 1
      }
    fi
    "$venv_python" -m pip install --upgrade pip
    "$venv_python" -m pip install -e "$script_dir"
    if ! "$venv_python" -c "from PyQt6.QtWidgets import QApplication; from gigamate.ui import run_gui"; then
      error "GigaMate Python environment failed its PyQt6/Center import check."
      return 1
    fi
    info "Installed via isolated venv: $venv_dir"
    return 0
  fi

  # Uninstall old package first if present
  pip uninstall -y gigabyte-keyboard-rgb 2>/dev/null || true
  # Remove an earlier pip --user install of gigamate so its ~/.local/bin
  # scripts cannot conflict with the pipx symlinks we are about to create
  # (a previous version may have fallen back to pip --user).
  pip uninstall -y --break-system-packages gigamate 2>/dev/null ||
    pip uninstall -y gigamate 2>/dev/null || true

  info "Installing gigamate with pip..."
  if command -v pipx &>/dev/null; then
    # Give pipx --system-site-packages so distro-shipped PyQt6 / evdev /
    # optional GObject bindings are reachable inside the isolated venv.
    # pipx backed by uv cannot recreate an existing venv for
    # `install --force` ("A virtual environment already exists"), so
    # remove any existing venv first — this makes every upgrade install
    # cleanly via pipx instead of silently falling back to pip --user.
    local venv_dir="${PIPX_HOME:-$HOME/.local/share/pipx}/venvs/gigamate"
    if [ -d "$venv_dir" ]; then
      info "Removing existing pipx venv for a clean reinstall..."
      pipx uninstall gigamate >/dev/null 2>&1 || rm -rf "$venv_dir"
    fi
    if pipx install "$script_dir" --system-site-packages; then
      # pipx can report success yet produce a venv that cannot run
      # the tray (e.g. isolated from system PyGObject). Verify the
      # venv interpreter imports the system-bound modules before
      # trusting it; otherwise fall back to pip --user.
      local venv_py="${PIPX_HOME:-$HOME/.local/share/pipx}/venvs/gigamate/bin/python"
      if [ -x "$venv_py" ] && "$venv_py" -c \
        "import gigamate.daemon, gigamate.tray, gigamate.idle, gigamate.ui" 2>/dev/null; then
        info "Installed via pipx (verified: daemon + tray + Center imports OK)"
      else
        warn "pipx venv verification failed (daemon/tray/Center import) — falling back to pip --user"
        pipx uninstall gigamate 2>/dev/null || true
        pip install --user --break-system-packages "$script_dir" 2>/dev/null ||
          pip install --user "$script_dir"
        info "Installed via pip --user"
      fi
    else
      warn "pipx install failed — falling back to pip --user"
      pip install --user --break-system-packages "$script_dir" 2>/dev/null ||
        pip install --user "$script_dir"
      info "Installed via pip --user"
    fi
  else
    pip install --user --break-system-packages "$script_dir" 2>/dev/null ||
      pip install --user "$script_dir"
    info "Installed via pip --user"
  fi

  # Verify the Center (PyQt6) imports; a broken Qt install should be loud.
  # NOTE: ``import gigamate.ui`` alone no longer implies Qt (the GUI entry
  # point is lazily imported), so resolve ``run_gui`` to exercise Qt.
  if ! python3 -c "from gigamate.ui import run_gui" 2>/dev/null &&
    ! "${PIPX_HOME:-$HOME/.local/share/pipx}/venvs/gigamate/bin/python" -c "from gigamate.ui import run_gui" 2>/dev/null; then
    warn "GigaMate Center (PyQt6) failed to import."
    warn "Tray and CLI still work; run 'pip install PyQt6' (or install your"
    warn "distro's PyQt6 package) to enable the graphical Center."
  fi
}

# --- Install udev rule ---
install_udev() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  local rules_src="$script_dir/data/70-gigamate.rules"
  local rules_dst="/etc/udev/rules.d/70-gigamate.rules"
  local legacy_99="/etc/udev/rules.d/99-gigamate.rules"
  local legacy_old="/etc/udev/rules.d/99-gigabyte-keyboard-rgb.rules"
  local rules_changed=false

  header "Installing udev rule"

  # Remove rules from older releases before checking the new file. A stale
  # 99 rule must disappear even when the 70 rule is already current.
  local old_rule
  for old_rule in "$legacy_99" "$legacy_old"; do
    if [ -f "$old_rule" ]; then
      sudo rm -f "$old_rule"
      info "Removed old udev rule ($(basename "$old_rule"))."
      rules_changed=true
    fi
  done

  if [ -f "$rules_dst" ] && cmp -s "$rules_src" "$rules_dst"; then
    info "udev rule up to date: $rules_dst"
  else
    info "Installing udev rule (needs sudo)..."
    sudo install -Dm644 "$rules_src" "$rules_dst"
    rules_changed=true
  fi

  if [ "$rules_changed" = true ]; then
    sudo udevadm control --reload-rules 2>/dev/null || true
    sudo udevadm trigger 2>/dev/null || true
    info "udev rule installed. Reboot (or log out and back in) to apply the new permissions."
  else
    info "udev rule unchanged."
  fi
}

# --- Verify keyboard access after installing the rule ---
verify_udev_access() {
  local node=""
  local h id
  for h in /sys/class/hidraw/hidraw*; do
    [ -e "$h/device/uevent" ] || continue
    id="$(grep -h '^HID_ID=' "$h/device/uevent" 2>/dev/null || true)"
    case "$id" in
    *0003:00000414:* | *0003:00001044:* | *0003:000004D9:00008105*)
      node="/dev/$(basename "$h")"
      break
      ;;
    esac
  done

  if [ -z "$node" ]; then
    info "No Gigabyte keyboard hidraw node present; skipping access check."
    return
  fi

  local target_user="${SUDO_USER:-$USER}"
  if [ -z "$target_user" ]; then
    info "Cannot verify keyboard access: no target user detected."
    return
  fi
  if [ "$(id -u)" -eq 0 ] && [ "$target_user" = root ]; then
    info "Running as root; check keyboard access as a normal user after reboot."
    return
  fi

  local can_write=false
  if [ "$(id -u)" -eq 0 ]; then
    if command -v runuser >/dev/null 2>&1; then
      runuser -u "$target_user" -- test -w "$node" && can_write=true
    else
      info "Cannot verify keyboard access as root without runuser."
      return
    fi
  else
    test -w "$node" && can_write=true
  fi

  if [ "$can_write" = true ]; then
    info "Keyboard access OK: $node is writable by $target_user."
  else
    warn "Keyboard node $node is not writable by $target_user."
    warn "Reboot (or log out and back in) to apply the new permissions."
    warn "If it still fails, run 'gigamate doctor' after reboot."
  fi
}

# --- Configure GPU power management (Dynamic Boost / SmartShift) ---
configure_gpu_power() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

  header "Configuring GPU power management"

  # Only relevant on genuine Gigabyte laptops (DMI vendor).
  local is_gigabyte=false
  if [ -r /sys/class/dmi/id/sys_vendor ] &&
    grep -qiE "gigabyte|aorus|giga-byte" /sys/class/dmi/id/sys_vendor; then
    is_gigabyte=true
  fi
  if [ "$is_gigabyte" != true ]; then
    info "Non-Gigabyte hardware; skipping GPU power configuration."
    return
  fi

  # AMD SmartShift bias access is Gigabyte-only too.
  local ss_src="$script_dir/data/99-gigamate-smartshift.rules"
  local ss_dst="/etc/udev/rules.d/99-gigamate-smartshift.rules"
  if [ -f "$ss_src" ]; then
    if [ -f "$ss_dst" ] && cmp -s "$ss_src" "$ss_dst"; then
      info "SmartShift udev rule up to date: $ss_dst"
    else
      sudo cp "$ss_src" "$ss_dst" 2>/dev/null || true
      sudo udevadm control --reload-rules 2>/dev/null || true
      sudo udevadm trigger --subsystem-match=pci 2>/dev/null || true
      info "Installed SmartShift udev rule: $ss_dst"
    fi
  fi

  # Install polkit rule for nvidia-powerd if polkit rules dir exists
  local polkit_dir="/etc/polkit-1/rules.d"
  local polkit_src="$script_dir/data/50-gigamate-powerd.rules"
  local polkit_dst="$polkit_dir/50-gigamate-powerd.rules"

  if [ -d "$polkit_dir" ] && [ -f "$polkit_src" ]; then
    info "Installing polkit rule for nvidia-powerd management (needs sudo)..."
    sudo cp "$polkit_src" "$polkit_dst"
    sudo chmod 644 "$polkit_dst" 2>/dev/null || true
    info "Polkit rule installed: $polkit_dst"
  fi

  # Check for discrete NVIDIA GPU
  local has_nvidia=false
  if [ -d /sys/bus/pci/devices ]; then
    for v in /sys/bus/pci/devices/*/vendor; do
      if [ -f "$v" ] && grep -qi "0x10de" "$v"; then
        has_nvidia=true
        break
      fi
    done
  fi

  if [ "$has_nvidia" = true ]; then
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1 &&
      systemctl list-unit-files nvidia-powerd.service &>/dev/null; then
      info "NVIDIA GPU detected. Enabling nvidia-powerd for Dynamic Boost..."
      sudo systemctl enable --now nvidia-powerd.service 2>/dev/null || true
      info "nvidia-powerd systemd service enabled."
    elif [ -x /etc/sv/nvidia-powerd/run ] && command -v sv >/dev/null 2>&1; then
      info "NVIDIA GPU detected. Enabling the existing runit nvidia-powerd service..."
      if [ ! -e /var/service/nvidia-powerd ]; then
        sudo ln -s /etc/sv/nvidia-powerd /var/service/nvidia-powerd
      fi
      sudo sv up nvidia-powerd 2>/dev/null || true
      info "runit nvidia-powerd service enabled (when available)."
    fi
  fi
}

# --- Install privileged NVIDIA dGPU undervolt helper + polkit policy ---
install_dgpu_helper() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

  # Only on machines with a discrete NVIDIA GPU (including while gated off).
  local has_nvidia=false
  if [ -f /run/gigamate-dgpu-gate.json ]; then
    has_nvidia=true
  elif [ -d /sys/bus/pci/devices ]; then
    for v in /sys/bus/pci/devices/*/vendor; do
      if [ -f "$v" ] && grep -qi "0x10de" "$v"; then
        has_nvidia=true
        break
      fi
    done
  fi
  if [ "$has_nvidia" != true ]; then
    info "No discrete NVIDIA GPU; skipping dGPU undervolt helper."
    return
  fi

  header "Installing dGPU undervolt helper"

  local helper_src="$script_dir/data/gigamate-dgpu-nvml"
  local helper_dir="/usr/lib/gigamate"
  local helper_dst="$helper_dir/gigamate-dgpu-nvml"
  if [ -f "$helper_src" ]; then
    sudo install -d -m 755 "$helper_dir"
    sudo install -m 755 -o root -g root "$helper_src" "$helper_dst"
    info "Installed helper: $helper_dst"
  fi

  local action_src="$script_dir/data/org.gigamate.dgpu.policy"
  local action_dir="/usr/share/polkit-1/actions"
  if [ -d "$action_dir" ] && [ -f "$action_src" ]; then
    sudo install -m 644 -o root -g root "$action_src" "$action_dir/org.gigamate.dgpu.policy"
    info "Installed polkit action: $action_dir/org.gigamate.dgpu.policy"
  fi

  local rule_src="$script_dir/data/50-gigamate-dgpu.rules"
  local rule_dir="/etc/polkit-1/rules.d"
  if [ -d "$rule_dir" ] && [ -f "$rule_src" ]; then
    sudo install -m 644 -o root -g root "$rule_src" "$rule_dir/50-gigamate-dgpu.rules"
    info "Installed polkit rule: $rule_dir/50-gigamate-dgpu.rules"
  fi
}

# --- Install privileged dGPU power-gate helper, polkit policy & AC udev rule ---
install_dgpu_gate_helper() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

  local has_dgpu=false
  if [ -f /run/gigamate-dgpu-gate.json ]; then
    has_dgpu=true
  elif [ -d /sys/bus/pci/devices ]; then
    for d in /sys/bus/pci/devices/*; do
      [ -f "$d/vendor" ] && [ -f "$d/class" ] || continue
      local v c
      v="$(tr '[:upper:]' '[:lower:]' <"$d/vendor" 2>/dev/null || true)"
      c="$(tr '[:upper:]' '[:lower:]' <"$d/class" 2>/dev/null || true)"
      if [ "$v" = "0x10de" ] && [[ "$c" == 0x0300* || "$c" == 0x0302* ]]; then
        has_dgpu=true
        break
      fi
      if [ "$v" = "0x1002" ] && [[ "$c" == 0x0302* ]] && [ ! -d "$d/uma" ]; then
        has_dgpu=true
        break
      fi
    done
  fi
  if [ "$has_dgpu" != true ]; then
    info "No discrete GPU detected; skipping dGPU power-gate helper."
    return
  fi

  header "Installing dGPU power-gate helper"

  local helper_src="$script_dir/data/gigamate-dgpu-gate"
  local helper_dir="/usr/lib/gigamate"
  local helper_dst="$helper_dir/gigamate-dgpu-gate"
  if [ -f "$helper_src" ]; then
    sudo install -d -m 755 "$helper_dir"
    sudo install -m 755 -o root -g root "$helper_src" "$helper_dst"
    info "Installed helper: $helper_dst"
  fi

  local action_src="$script_dir/data/org.gigamate.dgpu-gate.policy"
  local action_dir="/usr/share/polkit-1/actions"
  if [ -d "$action_dir" ] && [ -f "$action_src" ]; then
    sudo install -m 644 -o root -g root "$action_src" "$action_dir/org.gigamate.dgpu-gate.policy"
    info "Installed polkit action: $action_dir/org.gigamate.dgpu-gate.policy"
  fi

  local rule_src="$script_dir/data/50-gigamate-dgpu-gate.rules"
  local rule_dir="/etc/polkit-1/rules.d"
  if [ -d "$rule_dir" ] && [ -f "$rule_src" ]; then
    sudo install -m 644 -o root -g root "$rule_src" "$rule_dir/50-gigamate-dgpu-gate.rules"
    info "Installed polkit rule: $rule_dir/50-gigamate-dgpu-gate.rules"
  fi

  local ac_src="$script_dir/data/99-gigamate-dgpu-ac.rules"
  local ac_dst="/etc/udev/rules.d/99-gigamate-dgpu-ac.rules"
  if [ -f "$ac_src" ]; then
    if [ -f "$ac_dst" ] && cmp -s "$ac_src" "$ac_dst"; then
      info "dGPU AC event udev rule up to date: $ac_dst"
    else
      sudo install -m 644 -o root -g root "$ac_src" "$ac_dst"
      sudo udevadm control --reload-rules 2>/dev/null || true
      info "Installed dGPU AC event udev rule: $ac_dst"
    fi
  fi
}

# Resolve an installed GigaMate executable without assuming pipx or ~/.local/bin.
gigamate_executable() {
  local name="$1" found=""
  found="$(command -v "$name" 2>/dev/null || true)"
  if [ -n "$found" ]; then
    printf '%s\n' "$found"
    return 0
  fi
  if [ -x "$HOME/.local/share/gigamate/venv/bin/$name" ]; then
    printf '%s\n' "$HOME/.local/share/gigamate/venv/bin/$name"
    return 0
  fi
  if [ -x "${PIPX_HOME:-$HOME/.local/share/pipx}/venvs/gigamate/bin/$name" ]; then
    printf '%s\n' "${PIPX_HOME:-$HOME/.local/share/pipx}/venvs/gigamate/bin/$name"
    return 0
  fi
  return 1
}

# Install a desktop-session autostart entry for systems without a systemd user manager.
install_xdg_autostart() {
  local name="$1" display_name="$2" executable="$3"
  local autostart_dir="${XDG_CONFIG_HOME:-$HOME/.config}/autostart"
  mkdir -p "$autostart_dir"
  cat >"$autostart_dir/$name.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=$display_name
Exec=$executable
Terminal=false
X-GNOME-Autostart-enabled=true
EOF
  info "Desktop autostart entry installed: $autostart_dir/$name.desktop"
}

# --- Install systemd user service ---
install_service() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  local service_src="$script_dir/data/gigamate.service"
  local service_dst="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigamate.service"

  header "Configuring GigaMate tray startup"

  # Remove old service if present
  local old_service="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigabyte-keyboard-rgb.service"
  if [ -f "$old_service" ]; then
    systemctl --user disable --now gigabyte-keyboard-rgb.service 2>/dev/null || true
    rm -f "$old_service"
    info "Removed old service (gigabyte-keyboard-rgb.service)."
  fi

  # Point the unit at the actual installed tray binary.
  local tray_bin
  tray_bin="$(gigamate_executable gigamate-tray 2>/dev/null || true)"
  [ -n "$tray_bin" ] || tray_bin="$HOME/.local/bin/gigamate-tray"

  if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    mkdir -p "$(dirname "$service_dst")"
    cp "$service_src" "$service_dst"
    sed -i "s|^ExecStart=.*|ExecStart=${tray_bin}|" "$service_dst" 2>/dev/null || true
    systemctl --user daemon-reload 2>/dev/null || true
    systemctl --user enable gigamate.service 2>/dev/null || true
    # Restart also replaces a stale tray process after an upgrade.
    systemctl --user restart gigamate.service 2>/dev/null || true
    info "systemd user service installed and (re)started."
    info "  Status: systemctl --user status gigamate.service"
  else
    install_xdg_autostart "gigamate-tray" "GigaMate Tray" "$tray_bin"
    info "No systemd user manager detected; using desktop-session autostart."
  fi
}

# --- Install the privileged ACPI driver repair helper (all laptops) ---
install_repair_helper() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

  header "Installing ACPI driver repair helper"

  local helper_src="$script_dir/data/gigamate-repair"
  local helper_dir="/usr/lib/gigamate"
  if [ -f "$helper_src" ]; then
    sudo install -d -m 755 "$helper_dir"
    sudo install -m 755 -o root -g root "$helper_src" "$helper_dir/gigamate-repair"
    info "Installed helper: $helper_dir/gigamate-repair"
  fi

  local action_src="$script_dir/data/org.gigamate.repair.policy"
  local action_dir="/usr/share/polkit-1/actions"
  if [ -d "$action_dir" ] && [ -f "$action_src" ]; then
    sudo install -m 644 -o root -g root "$action_src" "$action_dir/org.gigamate.repair.policy"
    info "Installed polkit action: $action_dir/org.gigamate.repair.policy"
  fi

  local rule_src="$script_dir/data/50-gigamate-repair.rules"
  local rule_dir="/etc/polkit-1/rules.d"
  if [ -d "$rule_dir" ] && [ -f "$rule_src" ]; then
    sudo install -m 644 -o root -g root "$rule_src" "$rule_dir/50-gigamate-repair.rules"
    info "Installed polkit rule: $rule_dir/50-gigamate-repair.rules"
  fi
}

# --- Install dGPU watcher service (NVIDIA or discrete AMD GPU) ---
install_dgpu_service() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  local svc_src="$script_dir/data/gigamate-dgpu.service"
  local svc_dst="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/gigamate-dgpu.service"

  # Meaningful for discrete NVIDIA or AMD GPUs (including while gated off).
  local has_dgpu=false
  if [ -f /run/gigamate-dgpu-gate.json ]; then
    has_dgpu=true
  elif [ -d /sys/bus/pci/devices ]; then
    for d in /sys/bus/pci/devices/*; do
      [ -f "$d/vendor" ] && [ -f "$d/class" ] || continue
      local v c
      v="$(tr '[:upper:]' '[:lower:]' <"$d/vendor" 2>/dev/null || true)"
      c="$(tr '[:upper:]' '[:lower:]' <"$d/class" 2>/dev/null || true)"
      if [ "$v" = "0x10de" ] && [[ "$c" == 0x0300* || "$c" == 0x0302* ]]; then
        has_dgpu=true
        break
      fi
      if [ "$v" = "0x1002" ] && [[ "$c" == 0x0302* ]] && [ ! -d "$d/uma" ]; then
        has_dgpu=true
        break
      fi
    done
  fi
  if [ "$has_dgpu" != true ] || [ ! -f "$svc_src" ]; then
    return
  fi

  header "Configuring dGPU watcher startup"

  local watch_bin
  watch_bin="$(gigamate_executable gigamate-dgpu-watch 2>/dev/null || true)"
  [ -n "$watch_bin" ] || watch_bin="$HOME/.local/bin/gigamate-dgpu-watch"

  if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    mkdir -p "$(dirname "$svc_dst")"
    cp "$svc_src" "$svc_dst"
    sed -i "s|^ExecStart=.*|ExecStart=${watch_bin}|" "$svc_dst" 2>/dev/null || true
    systemctl --user daemon-reload 2>/dev/null || true
    systemctl --user enable gigamate-dgpu.service 2>/dev/null || true
    systemctl --user restart gigamate-dgpu.service 2>/dev/null || true
    info "dGPU undervolt watcher installed and (re)started."
    info "  Status: systemctl --user status gigamate-dgpu.service"
  else
    install_xdg_autostart "gigamate-dgpu-watch" "GigaMate dGPU Watcher" "$watch_bin"
  fi
}

# --- Install desktop entry + icon ---
install_desktop_entry() {
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  local desktop_src="$script_dir/data/gigamate.desktop"

  header "Installing desktop entry and icon"

  # App menu entries
  local apps_dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
  mkdir -p "$apps_dir"
  cp "$desktop_src" "$apps_dir/gigamate.desktop"
  if [ -f "$script_dir/data/gigamate-center.desktop" ]; then
    cp "$script_dir/data/gigamate-center.desktop" "$apps_dir/gigamate-center.desktop"
  fi

  # Point launchers at the actual installed binaries (PATH may not include
  # ~/.local/bin when the session launches a .desktop file).
  local center_bin cli_bin
  center_bin="$(gigamate_executable gigamate-center 2>/dev/null || true)"
  cli_bin="$(gigamate_executable gigamate 2>/dev/null || true)"
  if [ -n "$center_bin" ] && [ -f "$apps_dir/gigamate-center.desktop" ]; then
    sed -i "s|^Exec=.*|Exec=${center_bin}|" "$apps_dir/gigamate-center.desktop" 2>/dev/null || true
  fi
  if [ -n "$cli_bin" ]; then
    sed -i "s|^Exec=.*|Exec=${cli_bin} center|" "$apps_dir/gigamate.desktop" 2>/dev/null || true
  fi
  info "App menu entries: $apps_dir/gigamate.desktop & gigamate-center.desktop"

  # Remove old desktop entry
  rm -f "$apps_dir/gigabyte-keyboard-rgb-tray.desktop" 2>/dev/null || true

  # Icons (base + dGPU dot + update badge variants: gigamate*.svg)
  local icon_dir="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"
  mkdir -p "$icon_dir"
  cp "$script_dir"/data/gigamate*.svg "$icon_dir/"
  if [ -f "$script_dir/data/checkbox-checked.svg" ]; then
    cp "$script_dir/data/checkbox-checked.svg" "$icon_dir/"
  fi
  rm -f "$icon_dir/gigabyte-keyboard-rgb.svg" 2>/dev/null || true

  # Refresh caches. Without an index.theme, gtk-update-icon-cache refuses to
  # run and a stale icon-theme.cache can shadow freshly installed icons, so
  # remove it in that case and let GTK rescan the directory.
  local icon_root="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor"
  if command -v gtk-update-icon-cache &>/dev/null && [ -f "$icon_root/index.theme" ]; then
    gtk-update-icon-cache -f "$icon_root" 2>/dev/null || true
  else
    rm -f "$icon_root/icon-theme.cache" 2>/dev/null || true
  fi
  if command -v update-desktop-database &>/dev/null; then
    update-desktop-database "$apps_dir" 2>/dev/null || true
  fi
  # Invalidate KDE Plasma 6 icon & theme caches in user-space so updated icons appear immediately.
  rm -f "${XDG_CACHE_HOME:-$HOME/.cache}/icon-cache.kcache" \
    "${XDG_CACHE_HOME:-$HOME/.cache}"/plasma_theme_*.kcache 2>/dev/null || true
  if command -v kbuildsycoca6 &>/dev/null; then
    kbuildsycoca6 --noincremental 2>/dev/null || true
  fi
  if command -v dbus-send &>/dev/null; then
    local _grp
    for _grp in 0 1 2 3 4 5; do
      dbus-send --type=signal /KIconLoader org.kde.KIconLoader.iconChanged int32:"$_grp" 2>/dev/null || true
    done
  fi
  info "Tray icon installed to icon theme."
}

# --- Migrate old config ---
migrate_config() {
  local old_config="${XDG_CONFIG_HOME:-$HOME/.config}/gigabyte-keyboard-rgb"
  local new_config="${XDG_CONFIG_HOME:-$HOME/.config}/gigamate"

  header "Migrating configuration"

  if [ -d "$old_config" ] && [ ! -d "$new_config" ]; then
    info "Migrating settings from $old_config to $new_config..."
    mkdir -p "$new_config"
    cp -r "$old_config"/* "$new_config"/ 2>/dev/null || true
    info "Settings migrated. Old config left in place for safety."
    info "  Remove it later: rm -r $old_config"
  elif [ -d "$old_config" ] && [ -d "$new_config" ]; then
    # The new dir may have been created by a running tray (config.json is
    # auto-migrated in Python), so still copy any un-migrated profiles.
    if [ -d "$old_config/profiles" ]; then
      mkdir -p "$new_config/profiles"
      cp -n "$old_config/profiles"/*.json "$new_config/profiles"/ 2>/dev/null || true
    fi
    info "Both old and new config found. Using new config."
  else
    info "No migration needed."
  fi
}

# --- Warn clearly on pre-2025 hardware lacking LampArray / WMBD(0xED) ---
check_v5_upgrade_compat() {
  local py_bin="$HOME/.local/share/gigamate/venv/bin/python"
  if [ ! -x "$py_bin" ]; then
    py_bin="${PIPX_HOME:-$HOME/.local/share/pipx}/venvs/gigamate/bin/python"
  fi
  [ -x "$py_bin" ] || py_bin="$(command -v python3 2>/dev/null || true)"
  [ -n "$py_bin" ] || return 0

  local report
  report="$("$py_bin" -c "
import os
warnings = []
try:
    from gigamate.lamparray import diagnose_lamparray
    diag = diagnose_lamparray() or {}
    if diag.get('status') in ('unsupported_firmware', 'unsupported_layout'):
        warnings.append('legacy_rgb:' + str(diag.get('reason') or diag.get('status')))
except Exception:
    pass
try:
    if os.path.isdir('/sys/devices/platform/gigamate_acpi'):
        from gigamate.power_limits import discover_acpi_profiles
        if not discover_acpi_profiles():
            warnings.append('no_wmbd_ed:ACPI driver bound, but WMBD(0xED) power profiles were not found in DSDT.')
except Exception:
    pass
for w in warnings:
    print(w)
" 2>/dev/null || true)"

  [ -n "$report" ] || return 0

  echo
  warn "======================================================================"
  warn "GigaMate 5.1.1 Hardware Compatibility Notice"
  warn "======================================================================"
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    warn "  • ${line#*:}"
  done <<<"$report"
  warn "GigaMate 5.1.1 uses pure zero-profile automatic discovery (HID LampArray"
  warn "and WMBD(0xED) AML) and dropped legacy 0x08 RGB & static JSON profiles."
  warn "Your existing ~/.config/gigamate settings & profiles were left intact."
  warn "To roll back safely to the final v4.x release (v4.5.3), run:"
  warn "  curl -fsSL https://raw.githubusercontent.com/goodeesh/GigaMate/v4.5.3/install.sh | bash -s -- --tag v4.5.3"
  warn "======================================================================"
  echo
}

main() {
  parse_args "$@"

  # Serialize concurrent installs/updates: the tray and CLI can both trigger
  # one, and two racing runs collide in DKMS ("already contains"). A second
  # concurrent run exits cleanly instead of corrupting the module tree.
  local lock_file="${XDG_RUNTIME_DIR:-/tmp}/gigamate-update.lock"
  exec 9>"$lock_file" 2>/dev/null || true
  if ! flock -n 9 2>/dev/null; then
    warn "Another GigaMate install/update is already running; skipping this one."
    exit 0
  fi

  if [ "$(id -u)" = "0" ]; then
    if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ] && [ -f "${BASH_SOURCE[0]:-}" ]; then
      info "Re-running install as ${SUDO_USER} (per-user install)..."
      exec sudo -u "$SUDO_USER" -H bash "${BASH_SOURCE[0]}" "$@"
    fi
    error "Do not run install.sh as root / via sudo."
    error "Run it as your normal user — it elevates only the steps that need root."
    exit 1
  fi

  if [ "$DO_CHECK" = true ]; then
    do_check
    exit 0
  fi

  # Pipe mode (curl | bash) has no checkout - fetch tag tarball first.
  local script_dir
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]:-.}")" 2>/dev/null && pwd || pwd)"
  ensure_checkout "$script_dir"
  script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

  if [ "$DO_UPDATE" = true ]; then
    echo "============================================"
    echo "  $DESCRIPTION - Update"
    echo "============================================"
    echo
  else
    echo "============================================"
    echo "  $DESCRIPTION"
    echo "============================================"
    echo
  fi

  if ! command -v python3 &>/dev/null; then
    error "Python 3 is required but not found."
    exit 1
  fi

  install_system_deps
  install_python_pkg
  build_kernel_module
  install_udev
  verify_udev_access
  configure_gpu_power
  install_dgpu_helper
  install_dgpu_gate_helper
  install_repair_helper
  # Migrate the old config/profiles *before* starting the tray: the tray
  # creates ~/.config/gigamate on launch, which would otherwise make
  # migrate_config take the "both exist" branch and skip user profiles.
  # Install icons/desktop entries *before* (re)starting the tray so an
  # upgraded tray loads the new icon assets rather than the previous ones.
  migrate_config
  install_desktop_entry
  install_service
  install_dgpu_service

  if [ "$DO_UPDATE" = true ]; then
    # install_service already restarted the tray; just drop the cached
    # update state so the new version re-checks fresh tomorrow.
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/gigamate/update_state.json" 2>/dev/null || true
    info "Cleared cached update state."
  fi

  check_v5_upgrade_compat

  echo
  echo "============================================"
  if [ "$DO_UPDATE" = true ]; then
    echo -e "${COLOUR_GREEN}  Updated successfully!${COLOUR_RESET}"
  else
    echo -e "${COLOUR_GREEN}  ✅ GigaMate installed successfully!${COLOUR_RESET}"
  fi
  echo "============================================"
  echo

  # Report detected capabilities without treating a built module as proof
  # that the laptop exposes a compatible ACPI device.
  local module_file=""
  local module_loaded=false
  local acpi_sysfs=false
  local has_acpi_call=false
  module_file="$(find "/lib/modules/$(uname -r)" \
    \( -name 'gigamate_acpi.ko' -o -name 'gigamate_acpi.ko.*' \) -print -quit 2>/dev/null || true)"
  [ -d /sys/module/gigamate_acpi ] && module_loaded=true
  if [ -f /sys/devices/platform/gigamate_acpi/profile ] ||
    [ -f /sys/devices/platform/gigamate_acpi/fan1_input ]; then
    acpi_sysfs=true
  fi
  [ -e /proc/acpi/call ] && has_acpi_call=true

  echo "  ℹ️  Keyboard RGB     — installer configured; device support is checked at runtime"
  if [ "$acpi_sysfs" = true ]; then
    echo "  ✅ Fan & Power      — gigamate_acpi sysfs interface detected"
  elif [ "$has_acpi_call" = true ]; then
    echo "  ⚠️  Fan & Power      — acpi_call device detected; backend availability depends on firmware methods"
  elif [ "$module_loaded" = true ]; then
    echo "  ⚠️  Fan & Power      — module is loaded, but no GigaMate ACPI sysfs controls were exposed"
    echo "      This does not by itself prove that the laptop is unsupported. Check: gigamate detect --acpi"
  elif [ -n "$module_file" ]; then
    echo "  ⚠️  Fan & Power      — module is installed but not loaded"
    echo "      Try: sudo modprobe gigamate_acpi; then inspect: dmesg | grep -i gigamate"
  else
    echo "  ⚠️  Fan & Power      — ACPI module was not installed for the running kernel"
    echo "      Check matching kernel headers and rerun install.sh after installing them."
  fi

  echo
  echo "  Commands:"
  echo "    gigamate center                  Launch GigaMate Center GUI"
  echo "    gigamate status                  Show hardware status"
  echo "    gigamate rgb static purple       Set keyboard colour (or #RRGGBB)"
  echo "    gigamate profile gaming          Set Gaming power profile"
  echo "    gigamate gpu power status        Check dGPU power gate status"
  echo "    gigamate-tray                    Launch system tray daemon"
  echo
  echo "  Diagnostics & reporting:"
  echo "    gigamate doctor                  Check hardware, permissions & drivers"
  echo "    gigamate profile report          Print hardware discovery summary"
  echo
  if [ -d /run/systemd/system ]; then
    echo "  Tray app auto-starts on login via the systemd user service."
    echo "  Manage: systemctl --user status gigamate.service"
  else
    echo "  Tray app auto-starts with your desktop session via XDG autostart."
    echo "  Manage: ${XDG_CONFIG_HOME:-$HOME/.config}/autostart/gigamate-tray.desktop"
  fi
  echo
  echo "  To uninstall:"
  echo "    ./uninstall.sh"
  echo
}

main "$@"
