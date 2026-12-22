# Pyroshine

<p align="center"><img src="assets/logo-no-text.png" alt="Pyroshine" width="160"></p>

<p align="center">
  <a href="https://github.com/karsyboy/pyroshine/actions/workflows/ci.yaml"><img src="https://github.com/karsyboy/pyroshine/actions/workflows/ci.yaml/badge.svg?branch=main" alt="CI status"></a>
  <a href="https://github.com/karsyboy/pyroshine/actions/workflows/stable.yaml"><img src="https://github.com/karsyboy/pyroshine/actions/workflows/stable.yaml/badge.svg?branch=main" alt="Release status"></a>
  <a href="https://github.com/karsyboy/pyroshine/actions/workflows/nightly.yaml"><img src="https://github.com/karsyboy/pyroshine/actions/workflows/nightly.yaml/badge.svg?branch=dev" alt="Nightly status"></a>
</p>

Pyroshine is a Linux game-streaming server based on
[Moonshine](https://github.com/hgaiser/moonshine). It runs each game in its
own hidden session on the host and streams it to
[Nightjar](https://github.com/RamazanKara/nightjar) or another
[Moonlight](https://moonlight-stream.org/)-compatible client. Your desktop
stays usable while you stream, and the host needs no monitor or desktop login.
Nightjar runs on Windows, Linux, macOS, Android, iOS and the
[Steam Deck](https://github.com/RamazanKara/nightjar/blob/main/docs/steam-deck.md).

- H.264, HEVC and AV1 hardware encoding for any Moonlight-compatible client.
- PyroWave, a high-bandwidth wavelet codec for Nightjar on a fast local
  network, in 4:2:0 or 4:4:4, SDR or HDR10.
- [Native HDR](docs/NATIVE_PRESENTATION.md), and VRR capture when the client
  asks for it (Nightjar's Real VRR).
- Keyboard, mouse, touch, pen, controllers with haptics, and surround sound.
  Xbox Elite, Steam Controller, Steam Deck and DualSense Edge stream as
  themselves with Nightjar ([details](docs/NATIVE_CONTROLLERS.md)).
- A [web interface](docs/MANAGEMENT.md) for pairing, settings, applications,
  stream status and diagnostics, which also streams to a browser. A tray icon
  appears while you are signed in to a desktop.

## Requirements

- **System:** x86_64 Linux with systemd and **glibc 2.39 or newer** for the
  prebuilt releases (check with `getconf GNU_LIBC_VERSION`). Older systems
  need a [source build](CONTRIBUTING.md#manually-building-the-app).
- **GPU:** one GPU that both captures and encodes. For H.264/HEVC/AV1 it needs
  a hardware encoder; Intel GPUs also need `intel-media-driver`. A GPU without
  one can still stream PyroWave to Nightjar. The health check in
  [step 2](#2-start) tells you what your GPU supports; see
  [GPU compatibility](docs/GPU_COMPATIBILITY.md).
- **Steam:** native Steam installed at `/usr/bin/steam` by the user who will
  stream. Flatpak Steam and other launchers work after
  [a configuration change](docs/TIPS.md#steam-or-games-are-missing).
- **Client:** [Nightjar](https://github.com/RamazanKara/nightjar), or Moonlight
  6.0 or newer, on a trusted LAN or VPN.

PyroWave additionally needs Nightjar and a hardware Vulkan GPU on both ends.
HDR needs a compatible game, client and display. Both are optional. The full
list is in [platform compatibility](docs/INSTALLATION.md#platform-compatibility).

## Installation

Pick the row for your host, then follow the [quick start](#quick-start).

| Host | How to install | Notes |
| --- | --- | --- |
| Arch Linux, CachyOS | [`[pyrowave]` pacman repository](#1-install) | Updates arrive with `sudo pacman -Syu`. |
| Debian, Ubuntu, Fedora, RHEL | [Release package](#1-install) | Or use the install script, which picks the package for you. |
| Fedora Atomic (Bazzite, Silverblue, Kinoite) | [Install script](docs/INSTALLATION.md#install-script-and-steamos) | Reboot after installing, before step 2. |
| SteamOS and other distributions | [Install script](docs/INSTALLATION.md#install-script-and-steamos) | Installs to `/opt/pyroshine`; run in Desktop Mode. |
| Any host without a desktop login | One of the above, plus [headless setup](docs/INSTALLATION.md#headless-setup) | Needed for logged-out streaming and gamepads. |
| NixOS | [NixOS guide](docs/NIXOS.md) | Uses the `moonshine` command and `moonshine.service`. |

Every installation includes the server, the web interface and the tray. It
does not start the server or open the firewall. Upgrades and every other
method are in the [installation guide](docs/INSTALLATION.md).

## Quick start

Run each command **on the host, as the user who owns your Steam library**
(the streaming user). Do not run Pyroshine as root; commands that need root
start with `sudo`.

### 1. Install

1. Install Steam and at least one game as the streaming user.
2. Install Pyroshine for your system:

   - **Arch Linux / CachyOS:** add the
     [`[pyrowave]` repository](https://github.com/karsyboy/pyrowave-packages#setup),
     then run:

     ```sh
     sudo pacman -Syu pyroshine-bin
     ```

   - **Debian / Ubuntu / Fedora / RHEL:** download your package from the
     [releases page](https://github.com/karsyboy/pyroshine/releases), then
     run one of these in the download folder:

     ```sh
     sudo apt install ./pyroshine_*.deb
     ```

     ```sh
     sudo dnf install ./pyroshine-[0-9]*.rpm
     ```

   - **Fedora Atomic, SteamOS and other distributions:** follow the
     [install script guide](docs/INSTALLATION.md#install-script-and-steamos),
     then come back to step 2.

3. On a headless host, complete the
   [headless setup](docs/INSTALLATION.md#headless-setup) now.

### 2. Start

1. Check the host before starting the server:

   ```sh
   pyroshine "$HOME/.config/moonshine/config.toml" healthcheck
   ```

   After a portable install (SteamOS and other `/opt` installs), `pyroshine`
   is on your `PATH` once you open a new login shell. Until then, use
   `/opt/pyroshine/bin/pyroshine` wherever this guide says `pyroshine`.

   Success ends with **Health checks passed**. **WARN** lines for **Gamepad
   isolation**, **uinput proxy** or **Sleep inhibit** are expected here: they
   need the `pyroshine` group, which the service adds. Fix any **FAIL** line with
   [healthcheck troubleshooting](docs/TIPS.md#healthcheck-fails). The first
   run also creates `~/.config/moonshine/config.toml` with Steam already set up.

2. Start the service and have it start at boot:

   ```sh
   sudo systemctl enable --now "pyroshine@$USER"
   ```

3. Confirm it is ready:

   ```sh
   journalctl -u "pyroshine@$USER" -b -n 60 --no-pager
   ```

   Look for **Pyroshine is ready and waiting for connections.** Use
   `sudo journalctl` if you are not allowed to read the journal.

4. Allow the [streaming ports](docs/INSTALLATION.md#network-and-firewall)
   through the host's firewall, from your LAN or VPN only.

### 3. Set up the web interface

1. Get a one-time setup code:

   ```sh
   pyroshine web setup
   ```

2. Open <http://127.0.0.1:47990/> in a browser on the host. On a headless
   host, first run `ssh -N -L 47990:127.0.0.1:47990 user@host` on your own
   computer and open the same address there.
3. Enter the code and choose an administrator password. The **Home** page
   appears.

Later, open the page from the **Pyroshine** application-menu entry or the
tray icon. See [the web interface guide](docs/MANAGEMENT.md#sign-in) for
password resets and remote access.

### 4. Pair

1. In Nightjar or Moonlight, select the host. If it is not listed, add the
   host's LAN or VPN address (`hostname -I` shows it). The client shows a PIN.
2. In the web interface, open **Clients**. The request appears there. On a
   desktop, the tray also shows a notification that opens it.
3. Check that the request is from your device, enter the PIN and select
   **Pair**.

Pairing worked when the device is listed under **Paired clients** and the
client shows the host's applications. No browser? Run `pyroshine pair` instead
([terminal pairing](docs/MANAGEMENT.md#pair-from-a-terminal)).

### 5. Play

1. Quit Steam on the host's desktop, if it is running.
2. In the client, select **Steam** or a game.

Games you install or remove appear in the client's list on their own. To add
other applications, use the web interface's **Applications** page. Saved
settings and new manual applications apply after a restart, which ends any
active stream: select **Restart now** in the web interface.

## Streaming with PyroWave

1. Pair Nightjar as above.
2. In Nightjar's settings, choose **PyroWave** as the video codec. It is
   offered when the client's GPU can decode it and the host advertises it.
3. Start with SDR and 4:2:0. Turn on HDR or 4:4:4 once that works.
4. Pick a bitrate your network can carry. PyroWave needs far more bandwidth
   than the standard codecs; on a wired link, Nightjar's default for the
   resolution and link speed is a good start.

If the host cannot stream the chosen mode, the stream fails with an error
instead of switching codecs. See
[Nightjar's PyroWave notes](https://github.com/RamazanKara/nightjar/blob/main/docs/pyrowave-decode.md)
for the client side and the
[PyroWave bitrate tip](docs/TIPS.md#stop-high-pyrowave-bitrates-from-losing-frames-on-the-host)
for links of 1 Gb/s and faster.

## Troubleshooting

| Symptom | Start here |
| --- | --- |
| The client cannot find or reach the host | [Host not found](docs/TIPS.md#host-not-found-or-connection-fails) |
| The service does not start | [Healthcheck fails](docs/TIPS.md#healthcheck-fails) |
| Pairing does not finish | [Pairing does not complete](docs/TIPS.md#pairing-does-not-complete) |
| Steam opens on the host, or the client says Steam is already running | [Close desktop Steam](docs/TIPS.md#close-a-desktop-steam-before-streaming-steam) |
| Gamepads do not work | [Input troubleshooting](docs/TIPS.md#keyboard-mouse-or-gamepads-do-not-work) |
| A launch or stream fails with an error | [Why a launch failed](docs/TIPS.md#read-why-a-launch-or-stream-failed) |
| PyroWave is not offered | [PyroWave unavailable](docs/TIPS.md#pyrowave-is-not-offered) |

When you [report a bug](https://github.com/karsyboy/pyroshine/issues), attach
a support bundle: run `pyroshine diag` as the streaming user, or use
**Logs → Diagnostics → Save support bundle**
([details](docs/TIPS.md#collect-a-support-bundle)). Also say which client and
stream settings you used.

## Documentation

- [Installation, headless setup, firewall and upgrades](docs/INSTALLATION.md)
- [Web interface, pairing and the tray](docs/MANAGEMENT.md)
- [Troubleshooting and recipes](docs/TIPS.md)
- [Configuration reference](docs/CONFIGURATION.md)
- [NixOS](docs/NIXOS.md)
- [All documentation](docs/README.md)
- [Building, testing and releasing](CONTRIBUTING.md)

## AI-assisted development

AI coding tools, including Codex, assist implementation, testing and documentation.
The maintainer directs the project. All changes require the same review,
validation and security standards, whether written by a human or with AI assistance.

## License and credits

Pyroshine is an independent community fork of
[Moonshine](https://github.com/hgaiser/moonshine), which builds on the Moonlight
ecosystem and work pioneered by [Sunshine](https://github.com/LizardByte/Sunshine).
It retains Moonshine's internal names and paths for compatibility. The
recommended client is [Nightjar](https://github.com/RamazanKara/nightjar), and
the codec is [PyroWave](https://github.com/Themaister/pyrowave), vendored with a
small patch series (`vendor/pyrowave-patches/`).

VRR streaming is based on [Nonary](https://github.com/Nonary)'s idea and
reference implementations in [Vibepollo](https://github.com/Nonary/Vibepollo)
and [moonlight-qt](https://github.com/Nonary/moonlight-qt)
([moonlight-stream/moonlight-qt#1956](https://github.com/moonlight-stream/moonlight-qt/pull/1956)).

Licensed under the [BSD 2-Clause License](LICENSE). Original copyright notices
are preserved; dependencies retain their own licenses.
