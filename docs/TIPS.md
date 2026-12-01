# Tips and troubleshooting

Start with the symptom below. Commands assume a native/portable installation
running for your current user. [NixOS](NIXOS.md) uses `moonshine.service`.
If journal access is denied, prefix `journalctl` with `sudo`.

| Problem | First action |
| --- | --- |
| Host missing or connection fails | [Check address and firewall](#host-not-found-or-connection-fails). |
| Server fails to start | Read `journalctl -u "pyroshine@$USER" -b -n 100 --no-pager`, then [check the host](#healthcheck-fails). |
| Pairing does not finish | [Use a fresh request and its PIN](#pairing-does-not-complete). |
| Launch or stream fails with an error | Read the client's error message, then **Diagnostics → Recent problems** in the web interface; [details](#read-why-a-launch-or-stream-failed). |
| Steam opens locally / "Steam is already running on the host" | Quit desktop Steam, then retry; [Steam workaround](#close-a-desktop-steam-before-streaming-steam), or [give the stream its own Steam](#use-another-steam-account-in-the-stream). |
| Server refuses to start: "bubblewrap cannot create a sandbox" | Install `bubblewrap`; on Ubuntu, [allow the sandbox](#ubuntu-allow-the-application-sandbox). |
| Steam or games missing / cannot launch | [Check default applications](#steam-or-games-are-missing). |
| Keyboard, mouse or gamepad unavailable | [Check input access](#keyboard-mouse-or-gamepads-do-not-work). |
| Web interface unreachable / no tray | [Web interface troubleshooting](MANAGEMENT.md#troubleshooting); `pyroshine pair` still works. |
| New settings have no effect | Choose **Restart now** after saving (or restart the service); this ends an active session. |

## Host not found or connection fails

1. Check the [service status and ready message](INSTALLATION.md#service-diagnostics).
2. Run `hostname -I` on the host. In Moonlight/Pyrolight, add its LAN or VPN IP
   manually. Choose the address reachable from that device, not a container
   address. Default listeners use IPv4 (`0.0.0.0`).
3. Check the [firewall ports](INSTALLATION.md#network-and-firewall). Host discovery
   uses multicast and may not cross VLANs/subnets or a VPN. A manually added IP
   can work even when discovery does not. Guest Wi-Fi/client isolation can block
   both discovery and streaming.
4. If pairing works but streaming fails, check UDP 47998–48000 as well as TCP
   48010. Client and host must share a compatible advertised codec. Start with
   SDR and a codec listed by the web interface's **Home** or healthcheck.

Do not solve discovery problems by exposing ports on a public router; use a VPN.

## Healthcheck fails

The standalone healthcheck binds the configured ports. Stop the server before
running it, as your streaming user; this ends any active stream:

```sh
sudo systemctl stop "pyroshine@$USER"
pyroshine "$HOME/.config/moonshine/config.toml" healthcheck
```

For portable installations, replace `pyroshine` with
`/opt/pyroshine/start-pyroshine.sh`. For a service override, use its actual config
path. There is no `--config` option. Fix `FAIL` results, then start again:

```sh
sudo systemctl start "pyroshine@$USER"
```

| Report | Corrective action |
| --- | --- |
| Ports in use | If the server is stopped, inspect `sudo ss -lntup` for another listener (for example Sunshine/Moonshine). Stop the conflicting service or configure distinct ports; do not run two servers on the defaults. |
| Render nodes / GPU / EGL / Vulkan / DMA-BUF / Codecs | Install the current hardware driver for your GPU using your distribution's instructions, then repeat the check. A GPU name alone does not guarantee the required capabilities. No usable encode profile or DMA-BUF support means this host cannot stream with the current setup. |
| Render access denied | Inspect `ls -l /dev/dri/renderD*` and the group named in the check. Give the streaming user that device group's access, then log out/in (reboot if the headless user manager retains old groups). Do not use world-writable device permissions. |
| Color conversion warning/failure | The GPU converted the check pattern to the listed format with wrong colors, so those profiles are not offered (streams would show wrong colors). This is a Pyroshine or driver bug, not a setting: report it with the check output or **Copy diagnostics**. Meanwhile use the profiles the check still lists, or PyroWave. |
| Codecs: only PyroWave can stream from this GPU | No encoder for H.264/HEVC/AV1 is usable: the driver has no Vulkan Video encoder (Intel GPUs with Mesa; the **Vulkan** line says why) and VA-API or NVENC is missing or unusable (each profile's reason says which). On Intel, install libva and Intel's media driver (`intel-media-driver`) and restart; otherwise stream with Pyrolight and PyroWave. Moonlight clients are refused with the list of available profiles. See [GPU compatibility](GPU_COMPATIBILITY.md). |
| Capture/Vulkan device mismatch | The capture and encoder must use the same physical GPU. Follow [GPU selection](CONFIGURATION.md#compositor), using the identities in the error. There is no cross-GPU copy fallback. |
| Runtime dir / no session bus | Use a regular desktop login or enable [lingering](INSTALLATION.md#headless-setup); the packaged wrapper sets the runtime/bus paths. Streaming starts without the session bus, but the tray, `pyroshine pair`/`diag` and Desktop Mode need it. Do not run the server as root. |
| kcmp(2) blocked/unavailable | A warning when a seccomp filter blocks it or the kernel lacks `CONFIG_CHECKPOINT_RESTORE`: the PyroWave DMA-BUF import cache compares inode numbers instead (Linux 5.3 or later), and streaming works. `kcmp(2)` is preferred because a local process cannot fool it; allow it in the seccomp profile if you can. Any other error is a failure. |
| PyroWave unavailable | Optional if a conventional codec passes; use H.264/HEVC/AV1. For PyroWave, keep the package's matching library and compatible Pyrolight client; see [PyroWave](PYROWAVE.md). |
| Sleep inhibit warning | The native/portable service grants the `pyroshine` group; a direct terminal check may lack it. See [sleep inhibition](#prevent-the-host-from-suspending-while-streaming). The NixOS module grants it too. |
| input group warning | Needed for gamepads when logged out; follow [headless setup](INSTALLATION.md#headless-setup). Not required with working active-seat ACLs. |

Passing the standalone check verifies host prerequisites; it does not test an
actual client, game or stream. Startup runs its own check before listening.
While the server runs, use **Run checks** on the web interface's **Logs →
Diagnostics** instead: it repeats the checks without stopping the server, treats the server's
own listeners as in use by it, and repeats the GPU probes only while no session
streams. Each failed check shows what to change.

## Pairing does not complete

- Start pairing in the client first. An empty **Clients** page or "No pending
  pairing request" can mean the request expired, disconnected or was replaced.
  Retry and use the latest PIN/link.
- Approve in the web interface's **Clients** page, or run `pyroshine pair` as
  the server's user, without sudo. If the command cannot connect, check the
  service and lingering/session bus. A PIN applies to the request it was
  entered for; after the client sends a new request, enter its new PIN.
- The host-local `/pin` page of older releases answers 410; use one of the above.
- If new requests are disabled, enable **Allow new pairings** in the web interface's settings
  (or `webserver.enable_pairing`), save, and restart before retrying.
- **PIN accepted** is not proof that pairing completed. Wait for the client's
  application list; a wrong PIN can still fail the later handshake.

## Steam or games are missing

Fresh configurations already include **Steam** and a scanner for
`$HOME/.local/share/Steam`, launching `/usr/bin/steam`. Install and sign in to
Steam as the service's user, and install games before starting Pyroshine.
The scanner reads Steam's library locations and runs at server startup; restart
to pick up newly installed games. Pyroshine does not install games for you.

If Steam is listed but cannot launch, check that `/usr/bin/steam` exists and
quit any Steam already running on the local desktop. For Flatpak Steam, use the
[Flatpak recipe](#run-flatpak-steam-inside-pyroshines-compositor). For NixOS use
its [Steam configuration](NIXOS.md#install-and-configure). For other launchers,
set applications/scanners in the GUI or [configuration reference](CONFIGURATION.md#application).
Keep executable paths absolute when outside the service's PATH.
For crashes or launch timeouts, capture [application logs](#debug-a-failing-application).

## Keyboard, mouse or gamepads do not work

Native packages and the portable installer provide input-device rules and load
`uinput`/`uhid`. If the healthcheck reports missing modules, load them with
`sudo modprobe uinput uhid`. If they are loaded but access is denied, check the
installed rules: `/usr/lib/udev/rules.d/60-pyroshine.rules` for native packages,
`/etc/udev/rules.d/60-pyroshine.rules` for portable installs; NixOS installs the
same file through `services.udev.packages`.
After correcting integration, reload with `sudo udevadm control --reload-rules`
and `sudo udevadm trigger`, or reboot.

Without an active desktop seat, [input group membership](INSTALLATION.md#headless-setup)
is needed. Ensure the user's systemd manager and streamed games have the new
groups, not only a new shell. Do not make devices world-writable.

In Game Mode the game sees only the stream's gamepads: the sandbox starts it
with an empty `/dev/input`. `72-pyroshine-isolation.rules` gives the stream's
gamepads to the `pyroshine` group instead of the user at the seat; the service
runs with that group, and the health check reports when it does not. To give
one application your own controllers too, set `host_gamepads = true` for it.
Steam Input's virtual controllers in the stream need `/dev/cuse` (the `cuse`
module); the health check reports it as "uinput proxy".

## Missing libraries or an older system

If startup reports `GLIBC_2.39 not found`, upgrade the distribution or
[build from source](../CONTRIBUTING.md#manually-building-the-app). If a `.so` is missing, native
package users should check that the package manager resolved its dependencies;
portable users must supply [host runtime libraries](INSTALLATION.md#install-script-and-steamos).
`ldd /opt/pyroshine/bin/pyroshine` lists direct missing libraries for a portable
install, but Vulkan/EGL/encoder libraries loaded at runtime also need to work.
The [compatibility guide](INSTALLATION.md#platform-compatibility) distinguishes package
availability from verified compatibility.

## Application recipes

These are optional adjustments. Edit existing application entries rather than
adding a second Steam entry with the same title. Restart after configuration
changes. See the [reference](CONFIGURATION.md) for command fields and scanners.

- [Close local Steam automatically](#close-a-desktop-steam-before-streaming-steam)
- [Prevent suspend](#prevent-the-host-from-suspending-while-streaming)
- [GameMode](#run-games-in-high-performance-mode)
- [Gamescope resolution](#use-gamescope-with-the-clients-resolution)
- [Game fullscreen resolution](#match-a-games-fullscreen-resolution-to-the-stream)
- [Flatpak Steam](#run-flatpak-steam-inside-pyroshines-compositor)
- [Flatpak Bottles or Faugus Launcher](#run-flatpak-bottles-or-faugus-launcher-inside-pyroshines-compositor)
- [A full remote desktop](#run-a-desktop-environment-for-a-full-remote-desktop)
- [Application logs](#debug-a-failing-application)

## Close a desktop Steam before streaming Steam

Steam is single-instance per user: a Steam already running on the host's
desktop would take a streamed Steam launch over and open the game locally.
Pyroshine therefore refuses the launch while another Steam of the service's
user runs, and the client shows "Steam is already running on the host
(process N)". It never closes that Steam itself. Quit it manually, or edit the
existing Steam entry to close it automatically:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
pre_command = [
    ["/usr/bin/bash", "-c", "if pgrep -x steam >/dev/null; then /usr/bin/steam -shutdown &>/dev/null; for i in $(seq 1 30); do ! pgrep -x steam >/dev/null && break; sleep 1; done; fi"],
]
```

This closes local Steam and waits up to 30 seconds before streaming it. An
entry with a `pre_command` is not checked for a running Steam, since its hook
runs first; put the same `pre_command` on the `type = "steam"` scanner to
close a desktop Steam before streamed games too.
See [upstream issue #134](https://github.com/hgaiser/moonshine/issues/134).
A pre command runs on the host, outside the sandbox, so it can stop the
desktop's Steam. To keep the desktop's Steam running, give the streamed one
[a profile](#use-another-steam-account-in-the-stream) instead.

## Use another Steam account in the stream

Give the application a profile, a home folder of its own
(`~/.local/share/moonshine/profiles/<name>`) with its own `/tmp`:

```toml
[[application]]
title = "Steam (Alice)"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
profile = "alice"
```

The first stream starts a new Steam: it downloads its files (about 3 GB) and
asks for a login. Log in in the stream; Steam keeps the login in the profile.
The profile's Steam and the desktop's Steam do not see each other, so the
desktop's Steam can keep running (an application with a profile is not checked
for it). To list the profile's own games, add a Steam scanner with the same
profile:

```toml
[[application_scanner]]
type = "steam"
library = "~/.local/share/Steam"
command = ["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]
profile = "alice"
```

The other scanners have a `profile` too (see
[Configuration](CONFIGURATION.md#application_scanner)). A profile has its own
Steam library, so each profile downloads its games again, and Steam lets one
account play one game at a time. To delete a profile, remove its folder while
no stream uses it: `rm -rf ~/.local/share/moonshine/profiles/<name>` (Steam
leaves some folders read-only; `chmod -R u+w` it first if `rm` refuses). That
deletes its login, settings, games and saves that are not in the cloud.

## Leave a Steam stream from Steam's power menu

With the default `-steamos3` in the Steam command, Steam's power menu offers
**Switch to Desktop**; choosing it closes Steam, which ends the session. Steam
runs Pyroshine's `steamos-session-select` for it, which the sandbox puts first
in `PATH`. Without `-steamos3`, Steam looks for that program inside its own
runtime and nothing happens.

## Ubuntu: allow the application sandbox

Every Game Mode application runs in a bubblewrap sandbox, which needs
unprivileged user namespaces. Ubuntu 23.10 and later allow them only for
programs with an AppArmor profile. The `.deb` installs one
(`/etc/apparmor.d/pyroshine`), and the portable installer writes one for its
own path. If the health check still reports "bubblewrap cannot create a
sandbox", load it again:

```sh
sudo apparmor_parser -r -W /etc/apparmor.d/pyroshine
sudo systemctl restart "pyroshine@$USER"
```

## Prevent the host from suspending while streaming

The native/portable service and the [NixOS](NIXOS.md#headless-input-and-sleep)
module grant the `pyroshine` group and inhibit sleep automatically during
streams. For direct binary launches:

```sh
sudo usermod -aG pyroshine "$USER"
```

Log out/in to refresh groups. Manual installs also need the shipped policy and
group; follow [manual installation](../CONTRIBUTING.md#manual-installation-and-upgrade).
A sleep-inhibition warning does not prevent streaming, but the host may suspend.
To disable inhibition, set at the top of the configuration:

```toml
inhibit_sleep = false
```

## Run games in high-performance mode

Install [GameMode](https://github.com/FeralInteractive/gamemode), then set each
game's Steam launch option:

```sh
gamemoderun %command%
```

Use it for games, not Steam's application command: Steam can pass its
`LD_PRELOAD` into child processes and prevent launch. The daemon normally starts
through D-Bus. Check with `gamemoded -t`; if your package requires the `gamemode`
group, join it and log out/in:

```sh
sudo usermod -aG gamemode "$USER"
```

Without a working daemon, games may run without the requested optimizations.

## Stop high PyroWave bitrates from losing frames on the host

At 1 Gb/s and above, PyroWave keeps the host's network link nearly full. Most
distributions queue outgoing packets with `fq_codel`, which drops packets that
wait in the queue longer than 5 ms, so frames go missing before they leave the
host and the client shows "Slow connection to PC". Pyroshine warns in its log
when the host's network queue dropped packets during a stream:

```sh
journalctl -u pyroshine@$USER | grep "network queue dropped"
```

Use the `fq` queue on the interface that reaches your clients (`eno1` here; `ip
route get <client address>` shows it). It applies at once and lasts until reboot:

```sh
sudo tc qdisc replace dev eno1 root fq
```

To keep it after a reboot, make `fq` the default and reboot:

```sh
echo 'net.core.default_qdisc = fq' | sudo tee /etc/sysctl.d/90-pyroshine-fq.conf
```

Delete that file to go back to the distribution's default. A lower bitrate also
helps: [bandwidth calibration](BANDWIDTH_CALIBRATION.md) recommends one for your link.

## Lower PyroWave latency on a lightly loaded NVIDIA GPU

With only the desktop, a video or a frame-capped game running, an NVIDIA GPU can
stay at idle clocks while it streams. PyroWave then encodes several milliseconds
more slowly: on an RTX 3080 at 1080p60, host latency was 8.5 ms instead of 3.5 ms.
A game that loads the GPU raises the clocks by itself. To hold them while you
stream lighter content, lock the graphics clock (pick a value your GPU supports,
listed by `nvidia-smi -q -d SUPPORTED_CLOCKS`):

```sh
sudo nvidia-smi -lgc 1710,1710
```

The lock lasts until you reset it or the driver unloads, and the GPU draws more
power while it holds. Reset it after streaming:

```sh
sudo nvidia-smi -rgc
```

## Use Gamescope with the client's resolution

Install Gamescope and set the game's Steam launch option:

```sh
pyroshine-gamescope -- %command%
```

`pyroshine-gamescope` ships with Pyroshine (also as `moonshine-gamescope`). In a
stream it runs the game in fullscreen Gamescope at the client's resolution and
frame rate; outside a stream it runs the game as it is, so the same launch option
also works on the desktop. Extra Gamescope arguments go before the `--`, for
example `pyroshine-gamescope --hdr-enabled -- %command%`. For an application's
`command`, use `["pyroshine-gamescope", "--", "/path/to/game"]`. If the command
is not found, use its full path: `/usr/bin/pyroshine-gamescope` for the packages,
`/opt/pyroshine/bin/pyroshine-gamescope` for the portable install.

The wrapper runs this command, which you can also write out yourself to change it:

```sh
/usr/bin/gamescope -f -W "$MOONSHINE_CLIENT_WIDTH" -H "$MOONSHINE_CLIENT_HEIGHT" -w "$MOONSHINE_CLIENT_WIDTH" -h "$MOONSHINE_CLIENT_HEIGHT" -r "$MOONSHINE_CLIENT_FRAMERATE" -- %command%
```

Pyroshine supplies these variables to streamed applications and their children.
`-W/-H` set output size, `-w/-h` set game render size, and `-r` sets refresh rate.
Lower render sizes upscale; higher ones supersample. For 1.5× supersampling:

```sh
/usr/bin/gamescope -f -W "$MOONSHINE_CLIENT_WIDTH" -H "$MOONSHINE_CLIENT_HEIGHT" -w $((MOONSHINE_CLIENT_WIDTH * 3 / 2)) -h $((MOONSHINE_CLIENT_HEIGHT * 3 / 2)) -r "$MOONSHINE_CLIENT_FRAMERATE" -- %command%
```

Gamescope can also help with focus/scaling problems. Outside a stream, provide
fallbacks such as `${MOONSHINE_CLIENT_WIDTH:-2560}`; Pyroshine's variables are absent.

## Match a game's fullscreen resolution to the stream

Set the in-game resolution to the client's resolution, or use borderless/windowed
mode at that size, so frames reach the client without scaling. A fullscreen game
still set to a larger resolution from another client or monitor is shown whole,
scaled down into the stream, and the mouse reaches all of it, so you can open its
settings and change the resolution. Smaller windows are scaled up. Use
[Gamescope above](#use-gamescope-with-the-clients-resolution) to render at a
different internal resolution on purpose.

## Run Flatpak Steam inside Pyroshine's compositor

Replace the native Steam entry with:

```toml
[[application]]
title = "Steam Flatpak"
command = [
    "dbus-run-session", "--", "flatpak", "run",
    "com.valvesoftware.Steam", "steam://open/bigpicture",
]
```

For Flatpak Steam game scanning:

```toml
[[application_scanner]]
type = "steam"
library = "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam"
command = [
    "dbus-run-session", "--", "flatpak", "run",
    "com.valvesoftware.Steam", "steam://rungameid/{game_id}",
]
```

The separate D-Bus session prevents host portals from redirecting Flatpak to the
physical desktop. It keeps Pyroshine's display and audio environment effective.
Quit any existing Flatpak Steam before launching the stream.

## Run Flatpak Bottles or Faugus Launcher inside Pyroshine's compositor

Wrap the Bottles scanner's commands the same way:

```toml
[[application_scanner]]
type = "bottles"
command = [
    "dbus-run-session", "--",
    "flatpak", "run", "--command=bottles-cli", "com.usebottles.bottles",
    "run", "-b", "{bottle}", "--program-id", "{program_id}",
]
umu_command = [
    "dbus-run-session", "--",
    "flatpak", "run", "--command=bottles-cli", "com.usebottles.bottles",
    "umu", "run", "--game", "{umu_game}",
]
```

Flatpak Faugus Launcher works the same way:

```toml
[[application_scanner]]
type = "faugus"
command = [
    "dbus-run-session", "--",
    "flatpak", "run", "--command=/app/bin/faugus-launcher", "io.github.Faugus.faugus-launcher",
    "--game", "{game_id}",
]
```

As with Flatpak Steam, the separate D-Bus session keeps the host portal from
moving the game to the physical desktop.

## Run a desktop environment for a full remote desktop

Add your installed desktop as an application, for example Plasma:

```toml
[[application]]
title = "Plasma Desktop"
command = ["/usr/bin/startplasma-wayland"]
output_scale = 1.5
```

Or COSMIC:

```toml
[[application]]
title = "COSMIC Desktop"
command = ["/usr/bin/start-cosmic"]
env = { COSMIC_BACKEND = "winit" }
```

Run a nested compositor as a Wayland client, not as an X11 client. Pyroshine's
compositor gives a Wayland window the stream's resolution, but keeps an X11
window at the size it asks for and scales it to the stream, as it does for
games. COSMIC's compositor uses its X11 backend when `DISPLAY` is set, and its
X11 window asks for 1280x800, so the desktop would stay at 1280x800 whatever the
stream's resolution; `COSMIC_BACKEND = "winit"` selects its Wayland backend.

Other nested compositors use the same mechanism, such as `/usr/bin/sway`.
The packaged service supplies the runtime directory and session bus; Plasma
needs no extra wrapper. Log out of local Plasma first: two full sessions for
one user conflict through D-Bus and user services.

`output_scale` is optional (default `1.0`); it changes logical desktop size while
preserving the client's physical stream resolution. Fully stop/relaunch after
changing it. Use this setting rather than nested `kscreen-doctor` changes or
`QT_SCALE_FACTOR`, which can produce mismatched geometry/clipped panels.

This starts an already-authenticated user's desktop. A display manager/login
screen cannot run as a streamed application; keep host logins managed by the
system display manager.

## Read why a launch or stream failed

Pyroshine reports the cause of a failure where you can see it:

- **Launch failures** (missing command, failed hook, an application that exits
  right away, a port held by another program) are returned to the client, which
  shows them in its error dialog, for example *The application command 'heroic'
  was not found*. An application that exits during launch names its exit status
  or signal.
- **Rejected stream settings** (a codec, 4:4:4 or HDR combination the GPU did not
  pass at startup, invalid audio settings) reach Moonlight only as an RTSP error
  code. The web interface's **Diagnostics → Recent problems** lists the exact
  request and the profiles that work.
- **Sessions that end unexpectedly** show the cause on **Home**: the
  application's exit status or signal and how long after launch it ended, or
  the encoder failure that stopped the stream.

The desktop tray also notifies about these. **Logs → Session history** keeps each session's stop
reason after the page is closed.
**Copy diagnostics** on **Logs → Diagnostics** copies the host checks, session,
latest stream statistics and recent problems as one JSON report for a bug report;
it contains no keys, PINs or certificates.

## Collect a support bundle

For a bug report, attach a support bundle. In the web interface, use
**Diagnostics → Save support bundle**. From a terminal or over SSH, run as the
streaming user (without sudo):

```sh
pyroshine diag
```

It writes `pyroshine-diag-<date>-<time>.tar.gz` to the current directory
(`-o <file or directory>` chooses another place). The bundle holds the
diagnostic report, the last two minutes of stream statistics with GPU
readings, host and GPU details, the configuration, the service status and its
recent log, and `vulkaninfo --summary`. The web interface downloads the same
file.

Identifying values are replaced: the home directory, user and host names, the
server name, client names and IDs, certificate fingerprints, UUIDs and IP
addresses (`<lan-ip-1>`, `<ip-1>`, numbered consistently). Review the files
before sharing.

When the running server cannot be reached (it is stopped, older than the
command, or runs as another user), `pyroshine diag` collects what it can
itself and lists what it could not. It also runs the health check, unless a
Pyroshine server is running or `--no-health-check` is given. `--offline` skips
asking the server.

## Debug a failing application

Applications discard output by default. Capture it by editing the existing entry:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
stdout = "journal"
stderr = "journal"
```

Restart, retry the launch, then read its logs. The lines carry the
application's title:

```sh
journalctl -t 'Steam' -e
```

Add `-f` to follow retries. The sandbox's own errors (for example a command
that cannot start) go to the same output. Scanners also accept
`stdout`/`stderr`; file output such as `"append:/path/to/log.txt"` and the
other systemd output names are supported.
