#!/usr/bin/env bash
# Install, upgrade or remove Pyroshine. It picks the installation method for the system it runs on:
#
#   pacman  Arch and Arch-based distros: pyroshine-bin from the signed [pyrowave] repository
#   deb     Debian, Ubuntu and derivatives: the release .deb
#   rpm     Fedora, RHEL and derivatives: the release .rpm
#   ostree  Fedora Atomic (Bazzite, Silverblue, Kinoite, ...): the release .rpm, layered
#   opt     SteamOS and any other distro: the release tarball, unpacked into /opt/pyroshine
#
# An existing installation keeps its method. NixOS is not installed by this script: it uses the
# services.moonshine module (docs/NIXOS.md). Based on upstream Moonshine's moonshine-install.sh.
#
# Usage: curl -fsSL https://github.com/karsyboy/pyroshine/releases/latest/download/pyroshine-install.sh | bash
set -euo pipefail

# The release workflow writes the release tag here. Otherwise the script uses the latest release.
VERSION="__VERSION__"
REPO="karsyboy/pyroshine"
MIN_GLIBC="2.39"   # the glibc of the release build (ubuntu-24.04 in .github/workflows/release.yaml)
PYROSHINE_HOME="/opt/pyroshine"
USER="${USER:-$(id -un)}"

# The [pyrowave] pacman repository (github.com/karsyboy/pyrowave-packages).
PACMAN_REPO_SERVER="https://github.com/karsyboy/pyrowave-packages/releases/download/x86_64"
PACMAN_REPO_KEY_URL="https://raw.githubusercontent.com/karsyboy/pyrowave-packages/main/keys/pyrowave.asc"
PACMAN_REPO_KEY="A8054CC188EAE0293E3EA5B509DC88C65239130E"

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

info()  { echo -e "${BOLD}${CYAN}::${RESET} ${BOLD}$*${RESET}"; }
step()  { echo -e "  ${DIM}->${RESET} $*"; }
ok()    { echo -e " ${BOLD}${GREEN}✓${RESET} $*"; }
warn()  { echo -e " ${BOLD}${YELLOW} !${RESET} $*" >&2; }
die()   { echo -e " ${BOLD}${RED}✗${RESET} $*" >&2; exit 1; }

# When the script is piped into bash, stdin is the script itself. Interactive commands read the
# terminal instead, or nothing when there is no terminal.
has_tty() { (</dev/tty true) 2>/dev/null; }
with_tty() { if has_tty; then "$@" </dev/tty; else "$@" </dev/null; fi; }

prompt() {
  local question="$1" var="$2" default="$3"
  local yn prompt_str

  if [[ "$default" == "Y" ]]; then
    prompt_str="  ${question} [Y/n] "
  else
    prompt_str="  ${question} [y/N] "
  fi

  if has_tty; then
    read -r -p "$prompt_str" yn </dev/tty
    yn="${yn:-$default}"
  else
    echo -e "${prompt_str}${DIM}→ ${default} (non-interactive)${RESET}"
    yn="$default"
  fi

  if [[ "$yn" =~ ^[Yy] ]]; then printf -v "$var" true; else printf -v "$var" false; fi
}

prompt_text() {
  local question="$1" var="$2" default="$3"
  local val prompt_str="  ${question} [${default}] "

  if has_tty; then
    read -r -p "$prompt_str" val </dev/tty
    val="${val:-$default}"
  else
    echo -e "${prompt_str}${DIM}→ ${default} (non-interactive)${RESET}"
    val="$default"
  fi

  printf -v "$var" '%s' "$val"
}

# --- help ---

print_help() {
  cat <<EOF
pyroshine-install.sh — install, upgrade or remove Pyroshine

The script picks the installation method for this system. Run it again to upgrade.

Options:
  --method METHOD   Use this method: pacman, deb, rpm, ostree or opt (default: detect)
  --dry-run         Show the method and the commands, but change nothing
  --uninstall       Remove Pyroshine completely
  --enable          Enable the service on boot (default: prompt)
  --no-enable       Do not enable on boot
  --linger          Explicitly enable lingering (not required by Pyroshine)
  --no-linger       Do not enable lingering
  --input-group     Add the user to the input group, for gamepads when headless (default: prompt)
  --no-input-group  Do not change the user's groups
  --start           Start the service after install (default: prompt)
  --no-start        Do not start after install
  --healthcheck     Run a health check after install (default: prompt)
  --no-healthcheck  Skip the health check
  --user USER       Install for this user (default: current user)
  --help            Show this message

Run as your normal user. The script asks for sudo when needed.
EOF
  exit 0
}

# --- system detection ---

# shellcheck disable=SC1091
os_field() { ( . /etc/os-release 2>/dev/null; eval "printf '%s' \"\${$1:-}\"" ); }
OS_ID="$(os_field ID)"
OS_LIKE="$(os_field ID_LIKE)"
OS_NAME="$(os_field PRETTY_NAME)"
OS_NAME="${OS_NAME:-${OS_ID:-this system}}"

# True when the distro is, or derives from, one of the given IDs.
os_is() {
  local id
  for id in "$@"; do
    [[ " $OS_ID $OS_LIKE " == *" $id "* ]] && return 0
  done
  return 1
}

is_ostree() { [[ -e /run/ostree-booted ]]; }

# The [pyrowave] package that is installed: the stable or the prerelease channel.
pacman_package() {
  local package
  for package in pyroshine-bin pyroshine-prerelease-bin; do
    if pacman -Q "$package" &>/dev/null; then
      echo "$package"
      return
    fi
  done
}

# The method of an existing installation, if any.
installed_method() {
  if [[ -x "${PYROSHINE_HOME}/bin/pyroshine" ]]; then
    echo opt
  elif command -v pacman &>/dev/null && [[ -n "$(pacman_package)" ]]; then
    echo pacman
  elif is_ostree && rpm-ostree status 2>/dev/null | grep -qE '(^|[[:space:]])pyroshine(-[0-9][^[:space:]]*)?([[:space:]]|$)'; then
    echo ostree
  elif command -v dpkg-query &>/dev/null && dpkg-query -W -f='${Status}' pyroshine 2>/dev/null | grep -q 'install ok installed'; then
    echo deb
  elif ! is_ostree && command -v rpm &>/dev/null && rpm -q pyroshine &>/dev/null; then
    echo rpm
  fi
}

# Other pacman packages that this script must not touch: the release's own .pkg.tar.zst installed
# with `pacman -U` (named pyroshine), or a package you built yourself.
foreign_package() {
  if command -v pacman &>/dev/null; then
    # Not 'pacman -Q pyroshine': that also finds pyroshine-bin, which provides pyroshine.
    pacman -Qq 2>/dev/null | grep -xE 'pyroshine|pyroshine-git' | head -n1 || true
  fi
}

system_method() {
  if [[ "$OS_ID" == "nixos" ]]; then echo nixos
  elif [[ "$OS_ID" == "steamos" ]]; then echo opt          # read-only Arch: use /opt, not pacman
  elif is_ostree; then echo ostree
  elif os_is arch; then echo pacman
  elif os_is debian ubuntu; then echo deb
  elif os_is fedora rhel centos; then echo rpm
  else echo opt
  fi
}

# --- download ---

need_curl() { command -v curl &>/dev/null || die "curl not found. Install curl first."; }

resolve_version() {
  if [[ "$VERSION" == "__VERSION__" ]]; then
    need_curl
    step "Resolving the latest release..."
    VERSION=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
      | grep -oP '"tag_name":\s*"\K[^"]+' || true)
    [[ -n "$VERSION" ]] || die "could not resolve the latest version from the GitHub API"
  fi
}

# Download the release's SHA256SUMS into $WORKDIR once.
fetch_sums() {
  [[ -f "$WORKDIR/SHA256SUMS" ]] && return
  need_curl
  if ! curl -fsSL --retry 3 -o "$WORKDIR/SHA256SUMS" "https://github.com/${REPO}/releases/download/${VERSION}/SHA256SUMS"; then
    rm -f "$WORKDIR/SHA256SUMS"
    die "could not download SHA256SUMS for ${VERSION}"
  fi
}

# The release asset whose name matches the extended regex $1, from SHA256SUMS. Package file names
# carry the packager's version spelling (a prerelease is not spelled alike in .deb and .rpm), so
# they are looked up rather than built.
asset_matching() {
  fetch_sums
  local sum name found=""
  while read -r sum name; do
    name="${name#\*}"
    name="${name#./}"
    if [[ "$name" =~ $1 ]]; then
      [[ -z "$found" ]] || die "SHA256SUMS of ${VERSION} lists more than one asset matching $1"
      found="$name"
    fi
  done <"$WORKDIR/SHA256SUMS"
  [[ -n "$found" ]] || die "release ${VERSION} has no asset matching $1"
  echo "$found"
}

# Download a release asset into $WORKDIR and verify it against the release's SHA256SUMS.
fetch() {
  local asset="$1" base="https://github.com/${REPO}/releases/download/${VERSION}"
  need_curl
  fetch_sums

  step "Downloading ${DIM}${base}/${asset}${RESET}"
  curl -fsSL --retry 3 -o "$WORKDIR/$asset" "$base/$asset" || die "could not download ${asset}"

  local line="" sum name
  while read -r sum name; do
    name="${name#\*}"
    [[ "${name#./}" == "$asset" ]] && line="$sum  $asset"
  done <"$WORKDIR/SHA256SUMS"
  [[ -n "$line" ]] || die "SHA256SUMS has no checksum for ${asset}"
  (cd "$WORKDIR" && sha256sum --quiet -c - <<<"$line") || die "checksum mismatch for ${asset}"
  step "Verified $(du -h "$WORKDIR/$asset" | cut -f1) against SHA256SUMS"
}

# --- methods ---
#
# Each install_<method> adds its root commands to CMDS, except pacman: pacman runs interactively
# first, so you see and confirm what it upgrades.

install_pacman() {
  if ! grep -qE '^\[pyrowave\]' /etc/pacman.conf; then
    step "Adding the signed [pyrowave] repository to /etc/pacman.conf"
    if ! $DRY_RUN; then
      need_curl
      curl -fsSL --retry 3 -o "$WORKDIR/pyrowave.asc" "$PACMAN_REPO_KEY_URL" || die "could not download the repository key"
      # Check the key before pacman trusts it: the file must hold exactly the published key.
      if command -v gpg &>/dev/null; then
        local fingerprints
        fingerprints="$(gpg --batch --with-colons --show-keys "$WORKDIR/pyrowave.asc" 2>/dev/null | awk -F: '$1 == "fpr" { print $10; exit }')"
        [[ "$fingerprints" == "$PACMAN_REPO_KEY" ]] || die "the downloaded repository key is not ${PACMAN_REPO_KEY}"
      fi
      with_tty sudo pacman-key --add "$WORKDIR/pyrowave.asc"
      with_tty sudo pacman-key --lsign-key "$PACMAN_REPO_KEY"
      printf '\n[pyrowave]\nServer = %s\n' "$PACMAN_REPO_SERVER" | sudo tee -a /etc/pacman.conf >/dev/null
    fi
  fi

  # Keep the channel that is installed (stable or prerelease).
  local package
  package="$(pacman_package)"
  package="${package:-pyroshine-bin}"
  # -Syu, not -Sy: installing one package from a refreshed database without the rest is a
  # partial upgrade, which Arch does not support.
  step "Running: ${BOLD}sudo pacman -Syu --needed ${package}${RESET}"
  $DRY_RUN || with_tty sudo pacman -Syu --needed "$package"
}

install_deb() {
  local deb
  if $DRY_RUN; then deb="pyroshine_<version>_amd64.deb"; else deb="$(asset_matching '^pyroshine_.*_amd64\.deb$')"; fetch "$deb"; fi
  CMDS+=("DEBIAN_FRONTEND=noninteractive apt-get install -y --reinstall '$WORKDIR/$deb'")
}

install_rpm() {
  local rpm
  if $DRY_RUN; then rpm="pyroshine-<version>.x86_64.rpm"; else rpm="$(asset_matching '^pyroshine-[0-9].*\.x86_64\.rpm$')"; fetch "$rpm"; fi
  CMDS+=("dnf install -y '$WORKDIR/$rpm'")
}

install_ostree() {
  local rpm
  if $DRY_RUN; then rpm="pyroshine-<version>.x86_64.rpm"; else rpm="$(asset_matching '^pyroshine-[0-9].*\.x86_64\.rpm$')"; fetch "$rpm"; fi
  if [[ "$INSTALLED" == "ostree" ]]; then
    # A layered package cannot be installed again: swap the old one for the new one.
    CMDS+=("rpm-ostree uninstall pyroshine --install '$WORKDIR/$rpm'")
  else
    CMDS+=("rpm-ostree install '$WORKDIR/$rpm'")
  fi
}

install_opt() {
  local tarball="pyroshine-${VERSION}-linux-amd64.tar.zst" S="$WORKDIR/pyroshine"
  command -v zstd &>/dev/null || die "zstd not found. Install zstd first."
  if ! $DRY_RUN; then
    fetch "$tarball"
    step "Extracting..."
    tar --zstd -xf "$WORKDIR/$tarball" -C "$WORKDIR"
  fi

  CMDS+=(
    "mkdir -p '${PYROSHINE_HOME}/bin' '${PYROSHINE_HOME}/lib' '${PYROSHINE_HOME}/share/pyroshine' /etc/udev/rules.d /etc/modules-load.d /etc/sysusers.d /etc/polkit-1/rules.d /etc/systemd/user /usr/local/share/applications"

    # The server
    "install -m755 '${S}/bin/pyroshine' '${PYROSHINE_HOME}/bin/pyroshine'"

    # Remove presentation-layer artifacts left by previous portable releases.
    "rm -f '${PYROSHINE_HOME}/lib/libmoonshine_wsi.so'"
    "rm -f /etc/vulkan/implicit_layer.d/VkLayer_pyroshine_wsi.json /etc/vulkan/implicit_layer.d/VkLayer_moonshine_wsi.json"

    # The PyroWave encoder library. API 1.0 moved the soname to .so.1; drop the old library.
    "rm -f '${PYROSHINE_HOME}/lib/libpyrowave-shared.so.0'"
    "install -m755 '${S}/lib/libpyrowave-shared.so.1' '${PYROSHINE_HOME}/lib/libpyrowave-shared.so.1'"

    # The pinned NVIDIA TrueHDR runtime and its accompanying notices.
    "mkdir -p '${PYROSHINE_HOME}/lib/pyroshine'"
    "rm -rf '${PYROSHINE_HOME}/lib/pyroshine/truehdr'"
    "if [[ -d '${S}/lib/pyroshine/truehdr' ]]; then cp -R '${S}/lib/pyroshine/truehdr' '${PYROSHINE_HOME}/lib/pyroshine/truehdr'; fi"

    # The web management interface, served from share/
    "rm -rf '${PYROSHINE_HOME}/share/pyroshine/web'"
    "cp -R '${S}/share/pyroshine/web' '${PYROSHINE_HOME}/share/pyroshine/web'"

    # The gamescope wrapper (docs/TIPS.md), also under upstream's name
    "install -m755 '${S}/bin/pyroshine-gamescope' '${PYROSHINE_HOME}/bin/pyroshine-gamescope'"
    "ln -sf pyroshine-gamescope '${PYROSHINE_HOME}/bin/moonshine-gamescope'"

    # The install script itself, for upgrades and uninstalling
    "install -m755 '${S}/bin/pyroshine-install.sh' '${PYROSHINE_HOME}/bin/pyroshine-install.sh'"

    # Compatibility alias for existing scripts and customized units.
    "sed 's|/usr/bin/pyroshine|${PYROSHINE_HOME}/bin/pyroshine|g' '${S}/share/pyroshine/start-pyroshine.sh' > '${PYROSHINE_HOME}/start-pyroshine.sh'"
    "chmod 755 '${PYROSHINE_HOME}/start-pyroshine.sh'"

    # The service, and the user-session Desktop Mode guard (outside the server's cgroup)
    "sed 's|/usr/bin/pyroshine|${PYROSHINE_HOME}/bin/pyroshine|' '${S}/share/pyroshine/pyroshine@.service' > /etc/systemd/system/pyroshine@.service"
    "sed 's|/usr/bin/pyroshine|${PYROSHINE_HOME}/bin/pyroshine|' '${S}/share/pyroshine/pyroshine-desktop-guard.service' > /etc/systemd/user/pyroshine-desktop-guard.service"

    # udev rules, modules-load config, sysusers config and the polkit sleep-inhibit rule
    "cp '${S}/share/pyroshine/60-pyroshine.rules' /etc/udev/rules.d/60-pyroshine.rules"
    "cp '${S}/share/pyroshine/72-pyroshine-isolation.rules' /etc/udev/rules.d/72-pyroshine-isolation.rules"
    "cp '${S}/share/pyroshine/pyroshine-modules.conf' /etc/modules-load.d/pyroshine.conf"
    "cp '${S}/share/pyroshine/pyroshine-sysusers.conf' /etc/sysusers.d/pyroshine.conf"
    "cp '${S}/share/pyroshine/50-pyroshine-inhibit-sleep.rules' /etc/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules"
    # Not active until the owner copies it there too (docs/TIPS.md)
    "cp '${S}/share/pyroshine/51-pyroshine-power.rules' '${PYROSHINE_HOME}/share/pyroshine/51-pyroshine-power.rules'"

    # The application-menu entry for the web interface (the server shows the tray itself)
    "sed 's|^Exec=pyroshine |Exec=${PYROSHINE_HOME}/bin/pyroshine |' '${S}/share/pyroshine/pyroshine.desktop' > /usr/local/share/applications/pyroshine.desktop"
    # Its icons, which a tarball before 0.27 does not have. The new time of the theme's folder
    # tells desktops to read it again.
    "for icon in '${S}'/share/icons/hicolor/*/apps/pyroshine.png; do [[ -e \"\$icon\" ]] || continue; install -Dm644 \"\$icon\" \"/usr/local/share/\${icon##*/share/}\"; done"
    "touch /usr/local/share/icons/hicolor"

    # The licenses of the server and of the font that is built into it
    "install -m644 '${S}/LICENSE' '${S}/NotoSans-OFL.txt' '${PYROSHINE_HOME}/'"

    # PATH
    "echo 'export PATH=\"\${PATH}:${PYROSHINE_HOME}/bin\"' > /etc/profile.d/pyroshine.sh"

    # The AppArmor profile, which lets the application sandbox use user namespaces (Ubuntu). It
    # names the binary by its path, so point it at the copy here.
    "if [[ -d /etc/apparmor.d ]]; then sed 's|/usr/bin/pyroshine|${PYROSHINE_HOME}/bin/pyroshine|' '${S}/share/pyroshine/pyroshine.apparmor' > /etc/apparmor.d/pyroshine; fi"

    # Preserve /etc integration across SteamOS atomic updates
    "if [[ -d /etc/atomic-update.conf.d ]]; then cp '${S}/share/pyroshine/pyroshine-atomic-update.conf' /etc/atomic-update.conf.d/pyroshine.conf; fi"

    # The packages do these steps in their post-install scripts. Load the modules before the udev
    # trigger, so the rules also apply to their nodes.
    "systemctl daemon-reload"
    "systemd-sysusers || true"
    "modprobe uinput || true"
    "modprobe uhid || true"
    "modprobe cuse || true"
    "udevadm control --reload || true"
    "udevadm trigger || true"
    "if [[ -f /etc/apparmor.d/pyroshine && -d /sys/kernel/security/apparmor ]] && command -v apparmor_parser &>/dev/null; then apparmor_parser -r -W /etc/apparmor.d/pyroshine || true; fi"
    "systemctl reload-or-restart polkit.service || true"
  )
}

uninstall_cmds() {
  case "$1" in
    pacman) CMDS+=("pacman -Rns --noconfirm '$(pacman_package)'") ;;
    deb)    CMDS+=("apt-get remove -y pyroshine") ;;
    rpm)    CMDS+=("dnf remove -y pyroshine") ;;
    ostree) CMDS+=("rpm-ostree uninstall pyroshine") ;;
    opt)
      CMDS+=(
        "rm -rf '${PYROSHINE_HOME}'"
        "rm -f /etc/systemd/system/pyroshine@.service"
        "rm -f /etc/systemd/user/pyroshine-desktop-guard.service"
        "rm -f /etc/udev/rules.d/60-pyroshine.rules"
        "rm -f /etc/udev/rules.d/72-pyroshine-isolation.rules"
        "rm -f /etc/modules-load.d/pyroshine.conf"
        "rm -f /etc/sysusers.d/pyroshine.conf"
        "rm -f /etc/vulkan/implicit_layer.d/VkLayer_pyroshine_wsi.json"
        "rm -f /etc/polkit-1/rules.d/50-pyroshine-inhibit-sleep.rules"
        "rm -f /etc/polkit-1/rules.d/51-pyroshine-power.rules"
        "rm -f /etc/profile.d/pyroshine.sh"
        "rm -f /etc/atomic-update.conf.d/pyroshine.conf"
        "rm -f /usr/local/share/applications/pyroshine.desktop"
        "rm -f /usr/local/share/icons/hicolor/*/apps/pyroshine.png"
        "if [[ -d /usr/local/share/icons/hicolor ]]; then touch /usr/local/share/icons/hicolor; fi"
        "if [[ -f /etc/apparmor.d/pyroshine ]]; then rm -f /etc/apparmor.d/pyroshine; printf pyroshine > /sys/kernel/security/apparmor/.remove 2>/dev/null || true; fi"
        "systemctl daemon-reload || true"
        "udevadm control --reload || true"
      )
      ;;
  esac
}

# Run the collected root commands in one sudo call, after showing them.
run_cmds() {
  echo ""
  if $DRY_RUN; then
    echo -e "  ${DIM}Dry run. These commands would run with sudo:${RESET}"
  else
    echo -e "  ${DIM}The following commands will be run with sudo:${RESET}"
  fi
  echo ""
  local cmd
  for cmd in "${CMDS[@]}"; do
    echo "  $cmd"
  done
  echo ""
  $DRY_RUN || sudo bash -c "set -e; $(printf '%s\n' "${CMDS[@]}")" </dev/null
}

# Restore Desktop Mode before the server's executable or the guard's unit changes: the guard is a
# user unit that runs independently of the server.
stop_desktop_guard() {
  $DRY_RUN && return
  [[ "$1" == "$USER" ]] || return 0
  if systemctl --user cat pyroshine-desktop-guard.service >/dev/null 2>&1; then
    systemctl --user stop pyroshine-desktop-guard.service 2>/dev/null \
      || die "Cannot stop the desktop guard; restore Desktop Mode first."
  fi
}

print_nixos() {
  info "NixOS: use the services.moonshine module"
  echo ""
  echo "  This script does not install on NixOS. Add Pyroshine's flake and this to your configuration:"
  echo ""
  echo "    services.moonshine = {"
  echo "      enable = true;"
  echo "      user = \"${USER}\";"
  echo "    };"
  echo ""
  echo -e "  See ${BOLD}https://github.com/${REPO}/blob/main/docs/NIXOS.md${RESET}."
  exit 0
}

# --- main ---

main() {
  local METHOD="" UNINSTALL=false ENABLE_ON_BOOT="" LINGER="" INPUT_GROUP="" START_NOW="" HEALTHCHECK="" TARGET_USER=""
  DRY_RUN=false

  while [[ $# -gt 0 ]]; do
    case "$1" in
      -h|--help) print_help ;;
      --method) METHOD="${2:-}"; shift 2 ;;
      --dry-run) DRY_RUN=true; shift ;;
      --uninstall) UNINSTALL=true; shift ;;
      --enable) ENABLE_ON_BOOT=true; shift ;;
      --no-enable) ENABLE_ON_BOOT=false; shift ;;
      --linger) LINGER=true; shift ;;
      --no-linger) LINGER=false; shift ;;
      --input-group) INPUT_GROUP=true; shift ;;
      --no-input-group) INPUT_GROUP=false; shift ;;
      --start) START_NOW=true; shift ;;
      --no-start) START_NOW=false; shift ;;
      --healthcheck) HEALTHCHECK=true; shift ;;
      --no-healthcheck) HEALTHCHECK=false; shift ;;
      --user) TARGET_USER="${2:-}"; shift 2 ;;
      *) die "unknown option: $1" ;;
    esac
  done

  case "$METHOD" in
    ""|pacman|deb|rpm|ostree|opt) ;;
    *) die "unknown method: ${METHOD} (use pacman, deb, rpm, ostree or opt)" ;;
  esac

  # --- guards ---

  [[ $EUID -ne 0 ]] || die "do not run with sudo. Run as your normal user."
  [[ "$(uname -m)" == "x86_64" ]] || die "Pyroshine only supports x86_64"

  if [[ -z "$METHOD" && "$OS_ID" == "nixos" ]]; then
    print_nixos
  fi

  command -v sudo &>/dev/null || die "sudo not found"
  [[ -d /run/systemd/system ]] || die "Pyroshine needs systemd, and systemd is not running"

  INSTALLED="$(installed_method)"
  WORKDIR="$(mktemp -d)"
  trap 'rm -rf "$WORKDIR"; echo -ne "${RESET}"' EXIT
  CMDS=()

  # --- uninstall ---

  if $UNINSTALL; then
    local method="${METHOD:-$INSTALLED}"
    [[ -n "$method" ]] || die "Pyroshine is not installed by this script"
    info "Uninstalling Pyroshine (${method})"

    stop_desktop_guard "$USER"
    local unit
    while read -r unit _; do
      CMDS+=("systemctl disable --now '${unit}' || true")
    done < <(systemctl list-units --all --plain --no-legend 'pyroshine@*.service' 2>/dev/null)
    uninstall_cmds "$method"
    run_cmds
    $DRY_RUN || systemctl --user daemon-reload 2>/dev/null || true

    if $DRY_RUN; then
      ok "Dry run finished"
    elif [[ "$method" == "ostree" ]]; then
      ok "Pyroshine removed from the next deployment. Reboot to finish."
    else
      ok "Pyroshine uninstalled"
    fi
    exit 0
  fi

  # --- choose the method ---

  local foreign
  foreign="$(foreign_package)"
  if [[ -n "$foreign" && -z "$METHOD" ]]; then
    die "Pyroshine is installed as the pacman package '${foreign}'. Upgrade it with pacman, or remove it first to use the [pyrowave] repository."
  fi

  local reason
  if [[ -n "$METHOD" ]]; then
    reason="chosen with --method"
  elif [[ -n "$INSTALLED" ]]; then
    METHOD="$INSTALLED"; reason="the method of the current installation"
  else
    METHOD="$(system_method)"; reason="detected for ${OS_NAME}"
    if [[ "$METHOD" == "opt" && "$OS_ID" != "steamos" ]]; then
      warn "No Pyroshine package for ${OS_NAME}. Installing the release tarball into ${PYROSHINE_HOME}."
    fi
  fi
  if [[ -n "$INSTALLED" && "$INSTALLED" != "$METHOD" ]]; then
    die "Pyroshine is already installed with the '${INSTALLED}' method. Run with --uninstall first."
  fi
  if [[ "$METHOD" == "pacman" ]] && ! command -v pacman &>/dev/null; then
    die "the pacman method needs pacman"
  fi

  # The release binary links against the glibc of its build system. The pacman package is the
  # same binary.
  local glibc
  glibc="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
  glibc="${glibc#glibc }"
  [[ -n "$glibc" ]] || die "Pyroshine needs glibc, and this system does not use it"
  if [[ "$(printf '%s\n' "$MIN_GLIBC" "$glibc" | sort -V | head -n1)" != "$MIN_GLIBC" ]]; then
    die "Pyroshine needs glibc ${MIN_GLIBC} or newer, and ${OS_NAME} has ${glibc}. Upgrade the distro, or build from source (see https://github.com/${REPO}/blob/main/docs/BUILDING.md)."
  fi

  if [[ "$METHOD" == "pacman" ]]; then
    info "Installing Pyroshine from the [pyrowave] pacman repository (${reason})"
  else
    resolve_version
    info "Installing Pyroshine ${VERSION} with the '${METHOD}' method (${reason})"
  fi
  echo ""

  # --- prompts ---

  if [[ -z "$TARGET_USER" ]]; then
    prompt_text "Install for which user?" TARGET_USER "$USER"
  fi
  local user="$TARGET_USER"
  id -u "$user" &>/dev/null || die "user '$user' does not exist"

  local linger_needed=true
  if loginctl show-user "$user" -p Linger 2>/dev/null | grep -q "Linger=yes"; then
    linger_needed=false
    step "Linger already enabled for ${user}"
  fi

  local input_needed=true
  if id -nG "$user" | tr ' ' '\n' | grep -qx input; then
    input_needed=false
    step "${user} is already in the input group"
  fi

  echo ""

  # An rpm-ostree deployment is only active after a reboot: the service cannot run before then.
  local reboot_needed=false
  [[ "$METHOD" == "ostree" ]] && reboot_needed=true

  if [[ -z "$ENABLE_ON_BOOT" ]]; then
    prompt "Enable on boot?" ENABLE_ON_BOOT Y
  fi
  if $input_needed && [[ -z "$INPUT_GROUP" ]]; then
    prompt "Allow virtual gamepads when streaming headless (adds ${user} to the input group)?" INPUT_GROUP Y
  fi
  if $reboot_needed; then
    START_NOW=false; HEALTHCHECK=false
  else
    if [[ -z "$START_NOW" ]]; then
      prompt "Start now?" START_NOW Y
    fi
    if [[ -z "$HEALTHCHECK" ]]; then
      prompt "Run health check?" HEALTHCHECK Y
    fi
  fi
  echo ""

  # --- install ---

  local start_script="/usr/bin/pyroshine"
  [[ "$METHOD" == "opt" ]] && start_script="${PYROSHINE_HOME}/bin/pyroshine"

  # Root commands outside the user's temporary directory need read access to it.
  chmod 755 "$WORKDIR"

  stop_desktop_guard "$user"
  # pacman runs at once, before the root commands: the stop and start below then restart the
  # service on the new binary.
  CMDS+=("systemctl stop 'pyroshine@${user}' 2>/dev/null || true")
  "install_${METHOD}"

  if $linger_needed && [[ "$LINGER" == "true" ]]; then
    CMDS+=("loginctl enable-linger '${user}' || true")
  fi

  if $input_needed && [[ "$INPUT_GROUP" == "true" ]]; then
    # Fedora Atomic keeps system groups in /usr/lib/group, which usermod cannot change.
    CMDS+=("if ! grep -q '^input:' /etc/group && [[ -f /usr/lib/group ]]; then grep '^input:' /usr/lib/group >> /etc/group; fi")
    CMDS+=("usermod -aG input '${user}'")
  fi

  if [[ "$HEALTHCHECK" == "true" ]]; then
    CMDS+=("echo ''")
    CMDS+=("echo ':: Running health check'")
    CMDS+=("systemd-run --quiet --wait --pipe -p 'User=${user}' -p 'SupplementaryGroups=pyroshine render' '${start_script}' healthcheck || true")
  fi

  # Reenable also migrates old default.target.wants links to multi-user.target. Its --now only
  # try-restarts (a stopped service stays stopped), so restart explicitly: that also starts it.
  if ! $reboot_needed; then
    if [[ "$ENABLE_ON_BOOT" == "true" && "$START_NOW" == "true" ]]; then
      CMDS+=("systemctl reenable 'pyroshine@${user}'")
      CMDS+=("systemctl restart 'pyroshine@${user}'")
    elif [[ "$ENABLE_ON_BOOT" == "true" ]]; then
      CMDS+=("systemctl reenable 'pyroshine@${user}'")
    elif [[ "$START_NOW" == "true" ]]; then
      CMDS+=("systemctl start 'pyroshine@${user}'")
    fi
  fi

  run_cmds

  if $DRY_RUN; then
    ok "Dry run finished"
    exit 0
  fi

  if [[ "$METHOD" == "pacman" ]]; then
    ok "Pyroshine installed"
  else
    ok "Pyroshine ${VERSION} installed"
  fi

  echo ""
  if $reboot_needed; then
    # The health check binds the server's ports: run it before the service starts, or it reports
    # the service's own listeners as in use.
    step "Reboot to activate the new deployment. Then check the host, and start the service once it passes:"
    echo -e "    ${BOLD}pyroshine healthcheck${RESET}"
    if [[ "$ENABLE_ON_BOOT" == "true" ]]; then
      echo -e "    ${BOLD}sudo systemctl reenable pyroshine@${user}${RESET}"
      echo -e "    ${BOLD}sudo systemctl start pyroshine@${user}${RESET}"
    else
      echo -e "    ${BOLD}sudo systemctl start pyroshine@${user}${RESET}"
    fi
  elif [[ "$START_NOW" != "true" ]]; then
    step "Service not started. Run when ready:"
    echo -e "    ${BOLD}sudo systemctl start pyroshine@${user}${RESET}"
  fi
  if $input_needed && [[ "$INPUT_GROUP" == "true" ]]; then
    step "Log out and back in (or reboot) so the input group takes effect"
  fi

  echo ""
  echo -e "  ${DIM}status${RESET}  ${BOLD}systemctl status pyroshine@${user}${RESET}"
  echo -e "  ${DIM}config${RESET}  ${BOLD}$(getent passwd "$user" | cut -d: -f6)/.config/moonshine/config.toml${RESET}"
  echo -e "  ${DIM}manage${RESET}  ${BOLD}pyroshine web setup${RESET}, then open ${BOLD}http://127.0.0.1:47990/${RESET}"
  echo ""

  ok "Done"
}

# Everything runs from main, so bash has read the whole script before it starts: this matters when
# the script is piped into bash.
main "$@"
