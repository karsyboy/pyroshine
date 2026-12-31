# Pyroshine

<p align="center"><img src="assets/logo-no-text.png" alt="Pyroshine" width="160"></p>

<p align="center">
  <a href="https://github.com/karsyboy/pyroshine/actions/workflows/ci.yaml"><img src="https://github.com/karsyboy/pyroshine/actions/workflows/ci.yaml/badge.svg?branch=main" alt="CI status"></a>
  <a href="https://github.com/karsyboy/pyroshine/actions/workflows/stable.yaml"><img src="https://github.com/karsyboy/pyroshine/actions/workflows/stable.yaml/badge.svg?branch=main" alt="Release status"></a>
  <a href="https://github.com/karsyboy/pyroshine/actions/workflows/nightly.yaml"><img src="https://github.com/karsyboy/pyroshine/actions/workflows/nightly.yaml/badge.svg?branch=dev" alt="Nightly status"></a>
</p>

Pyroshine is a Linux game-streaming server based on
[Moonshine](https://github.com/hgaiser/moonshine). It runs each game in its own
hidden session and streams it to
[Nightjar](https://github.com/RamazanKara/nightjar) or another
[Moonlight](https://moonlight-stream.org/)-compatible client. Your desktop stays
usable while you stream, and the host needs no monitor or desktop login.

- **Video:** H.264, HEVC and AV1 hardware encoding for any Moonlight-compatible
  client, and PyroWave, a high-bandwidth codec for Nightjar on a fast local
  network. [HDR](docs/NATIVE_PRESENTATION.md) and variable refresh rate are
  supported.
- **Input and audio:** keyboard, mouse, touch, pen, surround sound, microphone,
  and controllers with haptics. With Nightjar, models such as DualSense Edge,
  Xbox Elite, Steam Controller and 8BitDo Ultimate 2 Wireless [appear as themselves](docs/NATIVE_CONTROLLERS.md).
- **Your real desktop:** optional [Desktop Mode](docs/DESKTOP_MODE.md) streams
  the KDE Plasma or GNOME desktop you are signed in to.
- **Web interface:** [pair devices, change settings, manage applications, watch
  the stream](docs/MANAGEMENT.md), or play in the browser. A tray icon appears
  while you are signed in to a desktop.

## Requirements

- **System:** x86_64 Linux with systemd and glibc 2.39 or newer (check with
  `getconf GNU_LIBC_VERSION`). On an older system,
  [build from source](docs/BUILDING.md).
- **GPU:** a GPU with a hardware video encoder. Intel GPUs also need
  `intel-media-driver`. A GPU without an encoder can still stream PyroWave to
  Nightjar. See [GPU compatibility](docs/GPU_COMPATIBILITY.md).
- **Steam:** native Steam at `/usr/bin/steam`. Flatpak Steam and other launchers
  need [a configuration change](docs/TIPS.md#steam-or-games-are-missing).
- **Client:** Nightjar (Windows, Linux, macOS, Android, iOS or Steam Deck), or
  Moonlight 6.0 or newer, on a trusted LAN or VPN.

HDR also needs a compatible game, client and display. The full list is in
[platform compatibility](docs/INSTALLATION.md#platform-compatibility).

## Quick start

Run each command **on the host, as the user who owns your Steam library**. Do
not run Pyroshine as root; commands that need root start with `sudo`.

### 1. Install

Install Steam and at least one game first. Then install Pyroshine:

| Host | How to install |
| --- | --- |
| Arch Linux, CachyOS | Add the [`[pyrowave]` repository](https://github.com/karsyboy/pyrowave-packages#setup), then run `sudo pacman -Syu pyroshine-bin` |
| Debian, Ubuntu | Download the `.deb` from the [latest release](https://github.com/karsyboy/pyroshine/releases/latest), then run `sudo apt install ./pyroshine_*.deb` |
| Fedora, RHEL | Download the `.rpm` from the [latest release](https://github.com/karsyboy/pyroshine/releases/latest), then run `sudo dnf install ./pyroshine-[0-9]*.rpm` |
| Fedora Atomic (Bazzite, Silverblue, Kinoite) | Use the [install script](docs/INSTALLATION.md#install-script-and-steamos), then reboot |
| SteamOS and other distributions | Use the [install script](docs/INSTALLATION.md#install-script-and-steamos); on SteamOS, in Desktop Mode |
| NixOS | Follow the [NixOS guide](docs/NIXOS.md) instead of this quick start |

If nobody signs in to a desktop on the host, also do the
[headless setup](docs/INSTALLATION.md#headless-setup), which gamepads need.

Installing does not start the server or open the firewall. Upgrades and nightly
builds are in the [installation guide](docs/INSTALLATION.md).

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

PyroWave needs Nightjar, a hardware Vulkan GPU on both ends and far more
bandwidth than the other codecs.

1. In Nightjar's settings, choose **PyroWave** as the video codec. It is offered
   when both the host and the client's GPU support it.
2. Start with SDR and 4:2:0. Turn on HDR or 4:4:4 once that works.
3. Keep Nightjar's default bitrate at first; it follows your resolution, frame rate
   and codec.

If the host cannot stream the chosen mode, the stream fails with an error
instead of switching codecs. On links of 1 Gb/s and faster, see the
[bitrate tip](docs/TIPS.md#stop-high-pyrowave-bitrates-from-losing-frames-on-the-host).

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

Found a bug? [Report it](CONTRIBUTING.md#report-a-bug) with a support bundle from
`pyroshine diag`.

## Documentation

- [Installation, headless setup, firewall and upgrades](docs/INSTALLATION.md)
- [Web interface, pairing and the tray](docs/MANAGEMENT.md)
- [Troubleshooting and recipes](docs/TIPS.md)
- [Configuration reference](docs/CONFIGURATION.md)
- [NixOS](docs/NIXOS.md)
- [All documentation](docs/README.md)
- [Changelog](docs/CHANGELOG.md)

## Contributing

Bug reports and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md)
covers both in a few steps; pull requests go to the `dev` branch.

## AI-assisted development

AI coding tools, including Claude Code and Codex, help with implementation,
testing and documentation. The maintainer directs the project, and every change
meets the same review, validation and security standards.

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
are preserved; dependencies retain their own licenses. Text in the stream is drawn with a
subset of [Noto Sans](https://github.com/notofonts/latin-greek-cyrillic), under the
[SIL Open Font License](moonshine-core/assets/fonts/OFL.txt).
