#!/usr/bin/env bash
set -euo pipefail

# --- terminal styling ---

if [[ -t 1 ]]; then
  BOLD='\033[1m'
  DIM='\033[2m'
  CYAN='\033[36m'
  GREEN='\033[32m'
  YELLOW='\033[33m'
  RED='\033[31m'
  RESET='\033[0m'
else
  BOLD='' DIM='' CYAN='' GREEN='' YELLOW='' RED='' RESET=''
fi

trap 'echo -ne "${RESET}"' EXIT

info()  { echo -e "${BOLD}${CYAN}::${RESET} ${BOLD}$*${RESET}"; }
step()  { echo -e "  ${DIM}->${RESET} $*"; }
ok()    { echo -e " ${BOLD}${GREEN}✓${RESET} $*"; }
warn()  { echo -e " ${BOLD}${YELLOW} !${RESET} $*" >&2; }
die()   { echo -e " ${BOLD}${RED}✗${RESET} $*" >&2; exit 1; }

prompt() {
  local question="$1" var="$2" default="$3"
  local yn prompt_str

  if [[ "$default" == "Y" ]]; then
    prompt_str="  ${question} [Y/n] "
  else
    prompt_str="  ${question} [y/N] "
  fi

  if [[ -t 0 ]]; then
    read -r -p "$prompt_str" yn
    yn="${yn:-$default}"
  elif (</dev/tty true) 2>/dev/null; then
    read -r -p "$prompt_str" yn </dev/tty
    yn="${yn:-$default}"
  else
    echo -e "${prompt_str}${DIM}→ ${default} (non-interactive)${RESET}"
    yn="$default"
  fi

  [[ "$yn" =~ ^[Yy] ]] && eval "$var=true" || eval "$var=false"
}

prompt_text() {
  local question="$1" var="$2" default="$3"
  local val prompt_str="  ${question} [${default}] "

  if [[ -t 0 ]]; then
    read -r -p "$prompt_str" val
    val="${val:-$default}"
  elif (</dev/tty true) 2>/dev/null; then
    read -r -p "$prompt_str" val </dev/tty
    val="${val:-$default}"
  else
    echo -e "${prompt_str}${DIM}→ ${default} (non-interactive)${RESET}"
    val="$default"
  fi

  eval "$var=\$val"
}

# --- help ---

print_help() {
  echo "pyroshine-install.sh — install Pyroshine (pyroshine runtime)"
  echo ""
  echo "Options:"
  echo "  --uninstall      Remove pyroshine completely"
  echo "  --enable         Enable the service on boot (default: prompt)"
  echo "  --no-enable      Do not enable on boot"
  echo "  --linger         Enable lingering for headless use (default: prompt)"
  echo "  --no-linger      Do not enable lingering"
  echo "  --start          Start the service after install (default: prompt)"
  echo "  --no-start       Do not start after install"
  echo "  --healthcheck    Run a health check after install (default: prompt)"
  echo "  --no-healthcheck Skip the health check"
  echo "  --user USER      Install for this user (default: current user)"
  echo "  --help           Show this message"
  echo ""
  echo "Run as your normal user. The script will ask for sudo when needed."
  exit 0
}

[[ "${1:-}" == "--help" ]] || [[ "${1:-}" == "-h" ]] && print_help

# --- guards ---

if [[ $EUID -eq 0 ]]; then
  die "do not run with sudo. Run as your normal user."
fi

USER="$USER"

if [[ "$(uname -m)" != "x86_64" ]]; then
  die "pyroshine only supports x86_64"
fi

if ! command -v sudo &>/dev/null; then
  die "sudo not found"
fi

# --- parse args ---

UNINSTALL=false
ENABLE_ON_BOOT=""
LINGER=""
START_NOW=""
HEALTHCHECK=""
TARGET_USER=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --uninstall) UNINSTALL=true; shift ;;
    --enable) ENABLE_ON_BOOT=true; shift ;;
    --no-enable) ENABLE_ON_BOOT=false; shift ;;
    --linger) LINGER=true; shift ;;
    --no-linger) LINGER=false; shift ;;
    --start) START_NOW=true; shift ;;
    --no-start) START_NOW=false; shift ;;
    --healthcheck) HEALTHCHECK=true; shift ;;
    --no-healthcheck) HEALTHCHECK=false; shift ;;
    --user) TARGET_USER="$2"; shift 2 ;;
    *) die "unknown option: $1" ;;
  esac
done

# --- uninstall ---

if [[ "$UNINSTALL" == "true" ]]; then
  info "Uninstalling pyroshine"

  if systemctl is-active --quiet "pyroshine@${USER}" 2>/dev/null; then
    step "Stopping pyroshine@${USER}.service..."
    sudo systemctl stop "pyroshine@${USER}" || true
  fi

  if systemctl is-enabled --quiet "pyroshine@${USER}" 2>/dev/null; then
    step "Disabling pyroshine@${USER}.service..."
    sudo systemctl disable "pyroshine@${USER}" || true
  fi

  # The guard is a user unit independent of the server. Restore before removal.
  if systemctl --user cat pyroshine-desktop-guard.service >/dev/null 2>&1; then
    systemctl --user stop pyroshine-desktop-guard.service || die "Restore Desktop Mode before uninstalling."
  fi
  step "Removing files..."
  sudo rm -rf /opt/pyroshine
  sudo rm -f /etc/systemd/system/pyroshine@.service
  sudo rm -f /etc/systemd/user/pyroshine-desktop-guard.service
  sudo rm -f /etc/udev/rules.d/60-pyroshine.rules
  sudo rm -f /etc/udev/rules.d/72-pyroshine-isolation.rules
  if [[ -f /etc/apparmor.d/pyroshine ]]; then
    sudo rm -f /etc/apparmor.d/pyroshine
    printf pyroshine | sudo tee /sys/kernel/security/apparmor/.remove >/dev/null 2>&1 || true
  fi
  sudo rm -f /etc/modules-load.d/pyroshine.conf
  sudo rm -f /etc/sysusers.d/pyroshine.conf
  sudo rm -f /etc/vulkan/implicit_layer.d/VkLayer_pyroshine_wsi.json
  sudo rm -f /etc/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules
  sudo rm -f /etc/profile.d/pyroshine.sh
  sudo rm -f /etc/atomic-update.conf.d/pyroshine.conf
  sudo rm -f /usr/local/share/applications/pyroshine.desktop
  systemctl --user daemon-reload || true
  sudo systemctl daemon-reload || true
  sudo udevadm control --reload || true

  ok "pyroshine uninstalled"
  exit 0
fi

# --- download ---

VERSION="__VERSION__"
if [[ "$VERSION" == "__VERSION__" ]]; then
  info "Resolving latest release"
  VERSION=$(curl -fsSL "https://api.github.com/repos/karsyboy/pyroshine/releases/latest" \
    | grep -oP '"tag_name":\s*"\K[^"]+')
  if [[ -z "$VERSION" ]]; then
    die "could not resolve latest version from GitHub API"
  fi
fi

info "Installing Pyroshine ${VERSION}"

URL="https://github.com/karsyboy/pyroshine/releases/download/${VERSION}/pyroshine-${VERSION}-linux-amd64.tar.zst"
step "Downloading ${DIM}${URL}${RESET}"
TMPFILE="$(mktemp)"
curl -fsSL --retry 3 -o "$TMPFILE" "$URL"

SIZE=$(du -h "$TMPFILE" | cut -f1)
step "Downloaded (${SIZE})"

step "Extracting..."
TMPDIR="$(mktemp -d)"
tar --zstd -xf "$TMPFILE" -C "$TMPDIR"
S="$TMPDIR/pyroshine"

echo ""

# --- prompts ---

if [[ -z "$TARGET_USER" ]]; then
  prompt_text "Install for which user?" TARGET_USER "$USER"
fi
USER="$TARGET_USER"

USER_UID=$(id -u "$USER" 2>/dev/null || true)
if [[ -z "${USER_UID:-}" ]]; then
  die "user '$USER' does not exist"
fi

if loginctl show-user "$USER" -p Linger 2>/dev/null | grep -q "Linger=yes"; then
  LINGER_NEEDED=false
  step "Linger already enabled for ${USER}"
else
  LINGER_NEEDED=true
fi

echo ""

if [[ -z "$ENABLE_ON_BOOT" ]]; then
  prompt "Enable on boot?" ENABLE_ON_BOOT Y
fi

if $LINGER_NEEDED && [[ -z "$LINGER" ]]; then
  prompt "Run while logged out?" LINGER Y
elif [[ -z "$LINGER" ]]; then
  LINGER=false
fi

if [[ -z "$START_NOW" ]]; then
  prompt "Start now?" START_NOW Y
fi

if [[ -z "$HEALTHCHECK" ]]; then
  prompt "Run health check?" HEALTHCHECK Y
fi

# Restore any active desktop before replacing the executable or its guard unit.
systemctl --user stop pyroshine-desktop-guard.service 2>/dev/null || {
  if systemctl --user is-active --quiet pyroshine-desktop-guard.service; then
    die "Cannot stop the desktop guard; restore Desktop Mode before upgrading."
  fi
}

# --- build and run privileged commands ---

PYROSHINE_HOME="/opt/pyroshine"

CMDS=(
  # Stop existing service
  "systemctl stop 'pyroshine@${USER}' 2>/dev/null || true"

  # Create directories
  "mkdir -p '${PYROSHINE_HOME}/bin'"
  "mkdir -p /etc/udev/rules.d"
  "mkdir -p /etc/modules-load.d"
  "mkdir -p /etc/sysusers.d"
  "mkdir -p /etc/polkit-1/rules.d"
  # Deploy pyroshine binary
  "cp '${S}/bin/pyroshine' '${PYROSHINE_HOME}/bin/pyroshine'"
  "chmod 755 '${PYROSHINE_HOME}/bin/pyroshine'"

  # Remove presentation-layer artifacts left by previous portable releases.
  "rm -f '${PYROSHINE_HOME}/lib/libmoonshine_wsi.so'"
  "rm -f /etc/vulkan/implicit_layer.d/VkLayer_pyroshine_wsi.json /etc/vulkan/implicit_layer.d/VkLayer_moonshine_wsi.json"

  # Deploy PyroWave encoder library
  "mkdir -p '${PYROSHINE_HOME}/lib'"
  # API 1.0 moved the soname to .so.1; drop the previous release's library.
  "rm -f '${PYROSHINE_HOME}/lib/libpyrowave-shared.so.0'"
  "cp '${S}/lib/libpyrowave-shared.so.1' '${PYROSHINE_HOME}/lib/libpyrowave-shared.so.1'"
  "chmod 755 '${PYROSHINE_HOME}/lib/libpyrowave-shared.so.1'"

  # Deploy the web management interface (served by pyroshine from share/)
  "rm -rf '${PYROSHINE_HOME}/share/pyroshine/web'"
  "mkdir -p '${PYROSHINE_HOME}/share/pyroshine'"
  "cp -R '${S}/share/pyroshine/web' '${PYROSHINE_HOME}/share/pyroshine/web'"

  # Deploy the install script itself for future upgrades/uninstall
  "cp '${S}/bin/pyroshine-install.sh' '${PYROSHINE_HOME}/bin/pyroshine-install.sh'"
  "chmod 755 '${PYROSHINE_HOME}/bin/pyroshine-install.sh'"

  # Deploy start script with path patched
  "sed -e 's|/usr/bin/pyroshine|${PYROSHINE_HOME}/bin/pyroshine|g' -e '/set -e/a export LD_LIBRARY_PATH=\"${PYROSHINE_HOME}/lib:\${LD_LIBRARY_PATH:-}\"' '${S}/share/pyroshine/start-pyroshine.sh' > '${PYROSHINE_HOME}/start-pyroshine.sh'"
  "chmod 755 '${PYROSHINE_HOME}/start-pyroshine.sh'"

  # Deploy service unit with path patched
  "sed 's|/usr/bin/start-pyroshine.sh|${PYROSHINE_HOME}/start-pyroshine.sh|' '${S}/share/pyroshine/pyroshine@.service' > /etc/systemd/system/pyroshine@.service"

  # The user-session guard runs outside the streaming server's cgroup.
  "mkdir -p /etc/systemd/user"
  "sed 's|/usr/bin/pyroshine|${PYROSHINE_HOME}/start-pyroshine.sh|' '${S}/share/pyroshine/pyroshine-desktop-guard.service' > /etc/systemd/user/pyroshine-desktop-guard.service"

  # Deploy udev rules
  "cp '${S}/share/pyroshine/60-pyroshine.rules' /etc/udev/rules.d/60-pyroshine.rules"
  "cp '${S}/share/pyroshine/72-pyroshine-isolation.rules' /etc/udev/rules.d/72-pyroshine-isolation.rules"

  # The AppArmor profile, which lets the application sandbox use user namespaces (Ubuntu). It
  # names the binary by its path, so point it at the copy here.
  "if [[ -d /etc/apparmor.d ]]; then sed 's|/usr/bin/pyroshine|${PYROSHINE_HOME}/bin/pyroshine|' '${S}/share/pyroshine/pyroshine.apparmor' > /etc/apparmor.d/pyroshine; fi"

  # Deploy modules-load config
  "cp '${S}/share/pyroshine/pyroshine-modules.conf' /etc/modules-load.d/pyroshine.conf"

  # Deploy sysusers config
  "cp '${S}/share/pyroshine/pyroshine-sysusers.conf' /etc/sysusers.d/pyroshine.conf"

  # Deploy polkit sleep-inhibit rules
  "cp '${S}/share/pyroshine/50-pyroshine-inhibit-sleep.rules' /etc/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules"

  # Create profile.d for PATH
  "echo 'export PATH=\"\${PATH}:${PYROSHINE_HOME}/bin\"' > /etc/profile.d/pyroshine.sh"

  # Preserve /etc integration across SteamOS atomic updates
  "if [[ -d /etc/atomic-update.conf.d ]]; then cp '${S}/share/pyroshine/pyroshine-atomic-update.conf' /etc/atomic-update.conf.d/pyroshine.conf; fi"

  # Reload systemd
  "systemctl daemon-reload"

  # Apply sysusers (creates pyroshine group)
  "systemd-sysusers || true"

  # Load kernel modules before the udev trigger, so the rules also apply to their nodes
  "modprobe uinput || true"
  "modprobe uhid || true"
  "modprobe cuse || true"

  # Reload udev rules
  "udevadm control --reload || true"
  "udevadm trigger || true"

  # Load the AppArmor profile
  "if [[ -f /etc/apparmor.d/pyroshine && -d /sys/kernel/security/apparmor ]] && command -v apparmor_parser &>/dev/null; then apparmor_parser -r -W /etc/apparmor.d/pyroshine || true; fi"

  # Reload polkit
  "systemctl reload-or-restart polkit.service || true"
)

CMDS+=(
  # Application-menu entry for the web interface. The server shows the tray
  # itself in desktop sessions.
  "mkdir -p /usr/local/share/applications"
  "sed 's|^Exec=pyroshine |Exec=${PYROSHINE_HOME}/bin/pyroshine |' '${S}/share/pyroshine/pyroshine.desktop' > /usr/local/share/applications/pyroshine.desktop"
)

if $LINGER_NEEDED && [[ "$LINGER" == "true" ]]; then
  CMDS+=("loginctl enable-linger '${USER}' || true")
fi

if [[ "$HEALTHCHECK" == "true" ]]; then
  CMDS+=("echo ''")
  CMDS+=("echo ':: Running health check'")
  CMDS+=("systemd-run --quiet --wait --pipe -p 'User=${USER}' -p 'SupplementaryGroups=pyroshine' -p 'DeviceAllow=/dev/uinput rw' -p 'DeviceAllow=/dev/uhid rw' -p 'DeviceAllow=char-drm rw' -p 'DeviceAllow=char-nvidia rw' -p 'DeviceAllow=char-nvidia-uvm rw' '${PYROSHINE_HOME}/start-pyroshine.sh' healthcheck || true")
fi

if [[ "$ENABLE_ON_BOOT" == "true" ]] || [[ "$START_NOW" == "true" ]]; then
  if [[ "$ENABLE_ON_BOOT" == "true" ]] && [[ "$START_NOW" == "true" ]]; then
    CMDS+=("systemctl enable --now 'pyroshine@${USER}'")
  elif [[ "$ENABLE_ON_BOOT" == "true" ]]; then
    CMDS+=("systemctl enable 'pyroshine@${USER}'")
  else
    CMDS+=("systemctl start 'pyroshine@${USER}'")
  fi
fi

echo ""
echo -e "  ${DIM}The following commands will be run with sudo:${RESET}"
echo ""
for cmd in "${CMDS[@]}"; do
  echo "  $cmd"
done
echo ""

sudo bash -c "$(printf '%s\n' "${CMDS[@]}")"

# Cleanup temp files
rm -rf "$TMPDIR" "$TMPFILE"

ok "Pyroshine ${VERSION} installed"

if [[ "$ENABLE_ON_BOOT" != "true" ]] && [[ "$START_NOW" != "true" ]]; then
  echo ""
  step "Service not started. Run when ready:"
  echo -e "    ${BOLD}systemctl start pyroshine@${USER}${RESET}"
elif [[ "$START_NOW" != "true" ]]; then
  echo ""
  step "Service enabled but not started. Run when ready:"
  echo -e "    ${BOLD}systemctl start pyroshine@${USER}${RESET}"
fi

echo ""
echo -e "  ${DIM}status${RESET}  ${BOLD}systemctl status pyroshine@${USER}${RESET}"
echo -e "  ${DIM}config${RESET}  ${BOLD}/home/${USER}/.config/moonshine/config.toml${RESET}"
echo -e "  ${DIM}manage${RESET}  ${BOLD}pyroshine web setup${RESET}, then open ${BOLD}http://127.0.0.1:47990/${RESET}"
echo ""

ok "Done"
