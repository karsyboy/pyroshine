# Installation and upgrades

This guide covers every way to install Pyroshine, what the host needs, the
extra setup for headless hosts, firewall ports and upgrades. For the shortest
path to a first stream, follow the [README quick start](../README.md#quick-start)
and come back here when it links to a section.

## Platform compatibility

**System.** The prebuilt packages and the portable release are built for
**x86_64 Linux** on Ubuntu 24.04 and need **glibc 2.39 or newer**:

```sh
getconf GNU_LIBC_VERSION
```

A `.deb` or `.rpm` installing is not proof that an older Debian, Ubuntu,
Fedora or RHEL release works. On an older system, upgrade the distribution or
[build from source](BUILDING.md); do not
replace its glibc by hand. Pyroshine also needs systemd, Linux 5.3 or newer,
and `dbus-daemon`. Game Mode and local management do not need a login,
lingering or the host user manager. A monitor or desktop session is optional.

**GPU.** One GPU must do both capture and encoding: EGL/GBM capture and Vulkan
DMA-BUF import on the **same** device. The health check tests the real driver
and profiles; the GPU model alone does not tell you what works. See
[GPU compatibility](GPU_COMPATIBILITY.md) for tested GPUs and drivers.

- H.264, HEVC and AV1 use Vulkan Video where the driver offers it, otherwise
  VA-API or NVENC. NVENC uses the NVIDIA driver's own libraries.
- Intel GPUs encode through VA-API, which needs libva and Intel's media
  driver. The packages recommend libva but do not install the driver:

  | Distribution | Install |
  | --- | --- |
  | Arch / CachyOS | `sudo pacman -S libva intel-media-driver` |
  | Debian / Ubuntu | `sudo apt install libva2 libva-drm2 intel-media-va-driver-non-free` |
  | Fedora | `sudo dnf install libva intel-media-driver` (RPM Fusion) |

- A GPU with no usable encoder still starts the server and offers only
  PyroWave to Nightjar.

**Application sandbox.** Every Game Mode application runs in a
[bubblewrap](https://github.com/containers/bubblewrap) sandbox, which needs
`bwrap` and unprivileged user namespaces. The packages depend on bubblewrap.
On Ubuntu 23.10 and newer, the `.deb` and the portable installer add the
AppArmor profile that allows the namespaces
([fix if it is not loaded](TIPS.md#ubuntu-allow-the-application-sandbox)).

**Optional features.** PyroWave needs Nightjar, the bundled encoder library
and a hardware Vulkan GPU with compute, timeline semaphores and external
memory; software Vulkan is refused. HDR needs a compatible game, a 10-bit
profile, client and display. VRR needs a client that presents by VRR (Nightjar's
Real VRR) and a VRR display. See [PyroWave](PYROWAVE.md) and [native HDR](NATIVE_PRESENTATION.md).

Where a sandbox blocks `kcmp(2)` (Podman's default seccomp profile, Flatpak),
Pyroshine compares DMA-BUF inode numbers instead and still streams.

## Native packages

Use these on Arch Linux, CachyOS, Debian, Ubuntu, Fedora and RHEL. Install
Steam and a GPU driver yourself first.

**Arch Linux / CachyOS (recommended).** Add the signed
[`[pyrowave]` repository](https://github.com/karsyboy/pyrowave-packages#setup),
then install the package. Later updates come with your normal system upgrade.

```sh
sudo pacman -Syu pyroshine-bin
```

`pyroshine-prerelease-bin` follows the nightly prereleases instead: a new build
for every change merged for testing. If one breaks something, you can
[roll back](#roll-back-a-nightly).

**Downloaded packages.** Download the package for your distribution from the
[releases page](https://github.com/karsyboy/pyroshine/releases). Each release
has a `SHA256SUMS` file for checking the download. In the download folder,
with only one version of the file present, run:

| Distribution | Install |
| --- | --- |
| Arch / CachyOS | `sudo pacman -U ./pyroshine-[0-9]*.pkg.tar.zst` |
| Debian / Ubuntu | `sudo apt install ./pyroshine_*.deb` |
| Fedora / RHEL | `sudo dnf install ./pyroshine-[0-9]*.rpm` |

The package manager installs the dependencies. The package contains the
server (`pyroshine`), its web interface, the desktop tray, the **Pyroshine**
application-menu entry, the PyroWave library, the `pyroshine@.service` unit,
the Desktop Mode guard user unit, udev rules, `uinput`/`uhid`/`cuse` module
loading, the `pyroshine` group and the sleep-inhibit polkit rule. It replaces
the older `pyroshine-ui` package. It does not start the server or open the
firewall.

Next: [start the server](../README.md#2-start).

## Install script and SteamOS

`pyroshine-install.sh` installs, upgrades and removes Pyroshine with the method
that suits the system. Use it on SteamOS, Fedora Atomic and distributions
without a package. It also works on Arch, Debian and Fedora family systems.
NixOS uses the [NixOS module](NIXOS.md) instead.

| System | Method | What it installs |
| --- | --- | --- |
| Arch Linux, CachyOS and other Arch derivatives | `pacman` | Adds the signed [`[pyrowave]` repository](https://github.com/karsyboy/pyrowave-packages#setup) (checking its key fingerprint) and runs `pacman -Syu pyroshine-bin`, or keeps `pyroshine-prerelease-bin` |
| Debian, Ubuntu and derivatives | `deb` | The release `.deb` |
| Fedora, RHEL and derivatives | `rpm` | The release `.rpm` |
| Fedora Atomic (Bazzite, Silverblue, Kinoite) | `ostree` | The release `.rpm`, layered with `rpm-ostree`; **reboot to finish** |
| SteamOS and other distributions | `opt` | The portable release in `/opt/pyroshine`, with its system files in `/etc`, and its application-menu entry and icons in `/usr/local/share` |

### Run the script

You need a normal user account with sudo, plus curl and systemd. The `opt`
method also needs `zstd`. On SteamOS, switch to Desktop Mode, open a terminal
and, if you have never set one, set a password with `passwd` so sudo works.

1. As the streaming user (not with sudo), download the script:

   ```sh
   curl -fsSL https://github.com/karsyboy/pyroshine/releases/latest/download/pyroshine-install.sh -o pyroshine-install.sh
   ```

2. Run it without starting the server, so you can read the health check
   first:

   ```sh
   bash pyroshine-install.sh --no-start
   ```

   It asks which user to install for, whether to start Pyroshine at boot,
   and whether to add the user to the `input` group for headless gamepads. It
   shows every command before running it with sudo, and checks each download
   against the release's `SHA256SUMS`.

   Success ends with **Done**. The health check output appears under
   **Running health check**; a failure there does not stop the install. Fix
   any **FAIL** line with [healthcheck troubleshooting](TIPS.md#healthcheck-fails).
   Fedora Atomic skips the health check until you reboot.

3. Finish for your method:

   - **pacman, deb, rpm:** start the service.

     ```sh
     sudo systemctl enable --now "pyroshine@$USER"
     ```

   - **opt (SteamOS and other distributions):** start the service the same
     way. A new login shell puts `/opt/pyroshine/bin` on your `PATH`; until
     you open one, use `/opt/pyroshine/bin/pyroshine` wherever other
     guides say `pyroshine`, for example
     `/opt/pyroshine/bin/pyroshine web setup`.

     ```sh
     sudo systemctl enable --now "pyroshine@$USER"
     ```

   - **ostree (Fedora Atomic):** reboot into the new deployment first. Then
     run the health check, and start the service only when it passes:

     ```sh
     systemctl reboot
     ```

     ```sh
     pyroshine "$HOME/.config/moonshine/config.toml" healthcheck
     sudo systemctl enable --now "pyroshine@$USER"
     ```

     Run the check first: while the service runs, the check reports its ports
     as in use.

4. If you added the user to `input`, log out and back in (or reboot).
5. Continue with [step 2 of the quick start](../README.md#2-start) at
   "Confirm it is ready".

On SteamOS, stay in Desktop Mode for the first stream and quit Steam before
starting streamed Steam: in Game Mode, the same user's Steam takes over the
launch. The `opt` method registers its `/etc` files for SteamOS atomic
updates when `/etc/atomic-update.conf.d` exists. Compatibility with every
future SteamOS update is not guaranteed.

The portable release relies on the host for Opus, libxkbcommon,
GBM/EGL, Wayland, libX11, libXRes, Vulkan and the GPU driver, the C++ runtime,
Xwayland and bubblewrap. Install missing ones with your system's package mechanism; see
[missing libraries](TIPS.md#missing-libraries-or-an-older-system).

### Options

| Option | Effect |
| --- | --- |
| `--method pacman\|deb\|rpm\|ostree\|opt` | Use this method instead of detecting one. |
| `--dry-run` | Show the method and every command; change nothing. |
| `--user USER` | Install for this user (default: the current user). |
| `--enable` / `--no-enable` | Start at boot, or not (default: ask). |
| `--linger` / `--no-linger` | Explicitly enable lingering, or leave it unchanged (not required). |
| `--input-group` / `--no-input-group` | Add the user to `input`, or not (default: ask). |
| `--start` / `--no-start` | Start after installing, or not (default: ask). |
| `--healthcheck` / `--no-healthcheck` | Run the health check, or not (default: ask). |
| `--uninstall` | Remove Pyroshine installed with this script. |

An existing installation keeps its method. The script refuses to touch a
`pyroshine` package installed with `pacman -U` or built yourself. A headless
host can install without questions:

```sh
bash pyroshine-install.sh --user "$USER" --enable --input-group --no-start
```

To upgrade, download and run the latest script again. To remove Pyroshine,
run it with `--uninstall`. The copy in `/opt/pyroshine/bin/` reinstalls the
version it came with, not the latest one.

For binaries you built yourself, see
[install your build](BUILDING.md#install-your-build).

## Headless setup

Do this on a host where nobody stays signed in to a desktop. Run the commands
as the streaming user (or replace `$USER` with that account):

Game Mode starts independently of the desktop. The packaged service creates
`/run/pyroshine-<user>` (mode 0700) and starts at `multi-user.target`.
The local management bus and Game Mode sockets stay in that runtime, not in
`/run/user/<uid>`. Running the executable outside systemd uses a private,
locked `/tmp/pyroshine-<uid>` directory instead.

For virtual gamepads without an active desktop seat:

```sh
sudo usermod -aG input "$USER"
```

Restart the service after changing group membership. The native service
also grants the `render` group for DRM render nodes; NixOS grants `video`.
On hosts with different device ownership, follow the GPU healthcheck guidance.
The installer does not enable lingering unless `--linger` is explicitly used,
and never disables lingering that other services may need.

Upgrading from an older version needs no extra step: the packages and the
install script move an enabled service from `default.target` to
`multi-user.target` themselves, leave a disabled one disabled, and keep
lingering as it was (it can be turned off with `sudo loginctl disable-linger
"$USER"`). Restart the service to run the new version, as after any upgrade.
Check custom drop-ins for dependencies on `graphical.target`,
`user@UID.service`, or `/run/user/UID`. The old startup script remains as a
compatibility alias only.

To manage a headless host from another computer, open the web interface
[through an SSH tunnel](MANAGEMENT.md#sign-in-over-ssh) or
[pair from a terminal](MANAGEMENT.md#pair-from-a-terminal). If diagnostics
report denied devices, see [input access](TIPS.md#keyboard-mouse-or-gamepads-do-not-work)
and [GPU access](TIPS.md#healthcheck-fails).

## Network and firewall

Allow these ports on the host **only from your trusted LAN or VPN**. Packages
and the install script do not change the firewall.

| Protocol | Default ports | Purpose |
| --- | --- | --- |
| TCP | 47989, 47984, 48010 | HTTP, HTTPS, RTSP |
| UDP | 47998, 47999, 48000, 48001 | Video, control and input, audio, client microphone |
| UDP | 5353 | Local discovery (mDNS) |
| TCP and UDP | 47990 | Web interface and browser streaming; only when you [open it to other devices](MANAGEMENT.md#access-from-another-device) |

With UFW, replace the subnet with your LAN's:

```sh
sudo ufw allow from 192.168.1.0/24 to any port 47984 proto tcp
sudo ufw allow from 192.168.1.0/24 to any port 47989 proto tcp
sudo ufw allow from 192.168.1.0/24 to any port 48010 proto tcp
sudo ufw allow from 192.168.1.0/24 to any port 47998:48001 proto udp
```

Discovery uses multicast, which may not cross VLANs, subnets or VPNs. Adding
the host's IP address by hand in the client works without it. Guest Wi-Fi
isolation can block the host completely. Changed ports need matching firewall
and client settings. The NixOS module's `openFirewall` opens the streaming,
microphone and discovery ports on every interface, and the web interface's
(47990) only when `settings.management.address` lets other computers reach it;
see [NixOS](NIXOS.md#install-and-configure).

The default streaming policy permits unencrypted media. The LAN/WAN encryption
options are documented in [Configuration](CONFIGURATION.md#stream); mode `2`
requires encrypted RTSP, audio and video for the matching peer addresses.
Keep the listeners on a trusted network and use a VPN for remote play.

## Upgrades and configuration

| Installation | Upgrade |
| --- | --- |
| Pacman repository | `sudo pacman -Syu` |
| Downloaded package | Install the new release with the [package command](#native-packages) |
| Install script | Download and run the latest script |
| NixOS | Update the flake input and rebuild; see [NixOS](NIXOS.md#settings-and-upgrades) |

After a package upgrade, restart the service. Restarting ends active streams
and also applies saved settings:

```sh
sudo systemctl restart "pyroshine@$USER"
```

Open web interface pages reconnect by themselves; reload them when they say
they are from another version. **Settings → Updates** in the web interface can
check for new releases and shows the steps for your installation.

Before moving to another machine or installation method, back up
`~/.config/moonshine` (settings and TLS identity) and `~/.local/share/moonshine`
(pairing state) somewhere private. Keep these `moonshine` names; Pyroshine
still uses them. The packaged unit always reads
`/home/<user>/.config/moonshine/config.toml`; a different home or file needs a
[service override](CONFIGURATION.md#file-location-and-loading). Hosts upgraded
from builds with a presentation layer need the
[presentation migration](NATIVE_PRESENTATION.md#upgrade-migration).

### Go back to an older version

Stable 0.26.0 and older know neither the permissions nor the stream settings of
your devices, and drop both. Each device then has full access again, also after
you return to this version. Before you go back, save a backup under
**Settings → Maintenance**, and
[restore it](MANAGEMENT.md#back-up-and-restore-the-settings) when you return.
Profiles, with their settings and PINs, come back by themselves; see
[running an older version](PROFILES.md#running-an-older-version).

### Roll back a nightly

The newest nightly on the [releases page](https://github.com/karsyboy/pyroshine/releases)
lists the five nightlies before it under **Previous nightlies**.

**Arch Linux / CachyOS.** The pacman repository keeps the same number of older
`pyroshine-prerelease-bin` packages. Install one by its version, which is
written without the first `-`:

```sh
sudo pacman -U https://github.com/karsyboy/pyrowave-packages/releases/download/x86_64/pyroshine-prerelease-bin-0.26.0prerelease.7-1-x86_64.pkg.tar.zst
```

The next `sudo pacman -Syu` moves you to the newest nightly again. To stay on the
older one for now, use `sudo pacman -Syu --ignore pyroshine-prerelease-bin`.

**Debian, Ubuntu, Fedora and RHEL.** Download the zip of the version you want,
unpack it and install the package from its folder:

```sh
sudo apt install --allow-downgrades ./pyroshine_*.deb
```

```sh
sudo rpm -U --oldpackage ./pyroshine-[0-9]*.rpm
```

Then restart the service. The install script cannot install from a zip, so
SteamOS and other portable installs cannot roll back this way.

## Service diagnostics

```sh
systemctl status "pyroshine@$USER" --no-pager
journalctl -u "pyroshine@$USER" -b -n 100 --no-pager
```

Look for the latest **Pyroshine is ready and waiting for connections.** An
active process may still be running its startup health check, or restarting
after a failure. Use `sudo journalctl` if you are not allowed to read the
journal. Next steps: [troubleshooting](TIPS.md) and
[application logs](TIPS.md#debug-a-failing-application).
