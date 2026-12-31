# Troubleshooting and recipes

Find your symptom in the table, or browse the groups below. The
[optional recipes](#optional-recipes) at the end change how games run.

Commands assume a native or portable installation running as the current
user. On a portable install, open a new login shell so `pyroshine` is on your
`PATH`, or run `/opt/pyroshine/bin/pyroshine` in its place. [NixOS](NIXOS.md) runs `moonshine` and
`moonshine.service`. If you are not allowed to read the journal, put `sudo`
before `journalctl`.

| Symptom | First step |
| --- | --- |
| The client cannot find or reach the host | [Check the address and firewall](#host-not-found-or-connection-fails) |
| Pairing does not finish | [Use a fresh request and its PIN](#pairing-does-not-complete) |
| The server does not start | Read `journalctl -u "pyroshine@$USER" -b -n 100 --no-pager`, then [check the host](#healthcheck-fails) |
| "bubblewrap cannot create a sandbox" | Install `bubblewrap`; on Ubuntu, [allow the sandbox](#ubuntu-allow-the-application-sandbox) |
| PyroWave is missing from the client | [PyroWave is not offered](#pyrowave-is-not-offered) |
| Steam or games are missing, or cannot launch | [Check the applications](#steam-or-games-are-missing) |
| Steam opens on the host, or "Steam is already running on the host" | [Quit desktop Steam](#close-a-desktop-steam-before-streaming-steam), or [give the stream its own Steam](#use-another-steam-account-in-the-stream) |
| A launch or stream fails with an error | [Read why it failed](#read-why-a-launch-or-stream-failed) |
| Keyboard, mouse or gamepads do not work | [Check input access](#keyboard-mouse-or-gamepads-do-not-work) |
| Moonlight on a Steam Deck has no gyro | [Give Moonlight the Deck's own controller](#use-the-gyro-of-a-steam-deck-with-moonlight) |
| "Slow connection to PC" at high PyroWave bitrates | [Fix the host's network queue](#stop-high-pyrowave-bitrates-from-losing-frames-on-the-host) |
| The web interface does not load, or there is no tray | [Web interface troubleshooting](MANAGEMENT.md#troubleshooting); `pyroshine pair` still works |
| New settings have no effect | Select **Restart now** after saving, or restart the service; this ends an active stream |

## Connection and pairing

### Host not found or connection fails

1. Check the [service status and ready message](INSTALLATION.md#service-diagnostics).
2. Run `hostname -I` on the host. In Nightjar or Moonlight, add the LAN or
   VPN address that the client can reach (not a container address). Listeners
   use IPv4 (`0.0.0.0`) by default.
3. Check the [firewall ports](INSTALLATION.md#network-and-firewall). Discovery
   uses multicast and may not cross VLANs, subnets or a VPN; a manually added
   address can work when discovery does not. Guest Wi-Fi or client isolation
   can block both.
4. If pairing works but streaming fails, check UDP 47998–48000 as well as TCP
   48010. Start with SDR and a codec that **Home** or the health check lists.

Do not expose ports on a public router to fix discovery; use a VPN.

### Pairing does not complete

- Start pairing in the client first. An empty **Clients** page or "No pending
  pairing request" can mean the request expired, disconnected or was replaced.
  Retry and use the newest PIN.
- Approve in **Clients**, or run `pyroshine pair` as the server's user,
  without sudo. If the command cannot connect, check that the service runs and
  that its local management socket is available to the same user. A PIN
  belongs to one request; after the client sends a new request, enter its new
  PIN.
- **The PIN could not be applied** is followed by the reason, for example that
  the request is no longer pending. Start pairing again in the client.
- If new pairings are off, turn on **Settings → Pairing & encryption → Allow
  new pairings** (`webserver.enable_pairing`), save and restart.
- **PIN accepted** does not prove pairing finished. Wait for the client's
  application list; a wrong PIN can still fail the next step.
- The host-local `/pin` page of older releases now answers 410; use one of the
  ways above.

## Server and host checks

### Healthcheck fails

The standalone health check binds the server's ports, so stop the server
first. This ends any active stream. Run it as the streaming user:

```sh
sudo systemctl stop "pyroshine@$USER"
pyroshine "$HOME/.config/moonshine/config.toml" healthcheck
```

If a service override uses another configuration file, pass that path; there
is no `--config` option. Fix each **FAIL**, then start again:

```sh
sudo systemctl start "pyroshine@$USER"
```

While the server runs, use **Run checks** on **Logs → Diagnostics** instead.
It repeats the checks without stopping the server, and repeats the GPU probes
only while nothing streams. Passing the check proves the host's prerequisites;
it does not test a client, a game or a stream.

| Report | What to do |
| --- | --- |
| Ports in use | With the server stopped, look for another listener with `sudo ss -lntup` (for example Sunshine or Moonshine). Stop it or give one server different ports; two servers cannot share the defaults. |
| Render nodes, GPU, EGL, Vulkan, DMA-BUF or Codecs | Install the current driver for your GPU and check again. Without a usable encoder profile or DMA-BUF support, this host cannot stream with its current setup. |
| Render access denied | Check `ls -l /dev/dri/renderD*` and the group the check names. Give the streaming user that group, then log out and in (reboot if a headless user manager keeps the old groups). Never make devices world-writable. |
| Color conversion warning or failure | The GPU converted the test pattern with wrong colors, so those profiles are not offered. This is a Pyroshine or driver bug, not a setting: report it with the check output or **Copy diagnostics**. Meanwhile use the profiles still listed, or PyroWave. |
| Codecs: only PyroWave can stream from this GPU | No H.264/HEVC/AV1 encoder works: the driver has no Vulkan Video encoder (Intel GPUs with Mesa; the **Vulkan** line says why) and VA-API or NVENC is missing (each profile's reason says which). On Intel, install libva and `intel-media-driver` ([table](INSTALLATION.md#platform-compatibility)) and restart. Otherwise stream PyroWave with Nightjar. See [GPU compatibility](GPU_COMPATIBILITY.md). |
| Capture/Vulkan device mismatch | Capture and encoding must use the same GPU. Select it with [`compositor.gpu`](CONFIGURATION.md#compositor), using the identities in the error. There is no cross-GPU fallback. |
| Runtime dir or no session bus | Check the service runtime and `dbus-daemon`. Game Mode and local management do not require a login; the tray and Desktop Mode use the real desktop bus. Never run the server as root. |
| bubblewrap cannot create a sandbox | Install `bubblewrap`. On Ubuntu, [load the AppArmor profile](#ubuntu-allow-the-application-sandbox). |
| kcmp(2) blocked or unavailable | A warning only: a seccomp filter blocks it or the kernel lacks `CONFIG_CHECKPOINT_RESTORE`. Pyroshine compares DMA-BUF inode numbers instead (Linux 5.3 or newer) and streams. Allow `kcmp` in the seccomp profile if you can; a local process cannot fool it. |
| PyroWave unavailable | Optional when a standard codec passes. See [PyroWave is not offered](#pyrowave-is-not-offered). |
| Gamepad isolation, uinput proxy or Sleep inhibit warnings about the `pyroshine` group | Expected when you run the check from a terminal: the `pyroshine@` service and the NixOS module add the group. When you run the server yourself, see [sleep inhibition](#prevent-the-host-from-suspending-while-streaming). |
| input group warning | Needed for gamepads while nobody is signed in; follow [headless setup](INSTALLATION.md#headless-setup). Not needed at an active desktop seat. |

### PyroWave is not offered

PyroWave is optional. When the health check or **Logs → Diagnostics** reports
it as unavailable:

1. Use a current Nightjar; PyroWave needs Nightjar, not Moonlight.
2. Keep the PyroWave library that came with your package or portable install.
   On current portable installs, run `/opt/pyroshine/bin/pyroshine` directly; older releases may require their startup wrapper.
3. Check that the GPU passes as hardware Vulkan; software Vulkan is refused.
   See [PyroWave](PYROWAVE.md).

To tell a PyroWave problem from a general one, try H.264, HEVC or AV1 with the
same client.

### Missing libraries or an older system

If startup reports `GLIBC_2.39 not found`, upgrade the distribution or
[build from source](BUILDING.md). If a `.so`
is missing, package users should check that the package manager installed the
dependencies; portable users must install the
[host libraries](INSTALLATION.md#run-the-script). For a portable install,
`ldd /opt/pyroshine/bin/pyroshine` lists missing direct libraries; Vulkan,
EGL, libX11, libXRes and encoder libraries loaded at runtime must also work.

### Ubuntu: allow the application sandbox

Every Game Mode application runs in a bubblewrap sandbox, which needs
unprivileged user namespaces. Ubuntu 23.10 and newer allow them only for
programs with an AppArmor profile. The `.deb` installs one
(`/etc/apparmor.d/pyroshine`), and the install script writes one for its own
path. If the health check still reports "bubblewrap cannot create a
sandbox", load the profile again:

```sh
sudo apparmor_parser -r -W /etc/apparmor.d/pyroshine
sudo systemctl restart "pyroshine@$USER"
```

## Games and applications

### Steam or games are missing

New configurations already include **Steam** and a Steam scanner for
`$HOME/.local/share/Steam`, which launch `/usr/bin/steam`. Install and sign in
to Steam as the service's user. Installed, removed and renamed games reach
clients within seconds while Pyroshine runs; if one is missing, select
**Rescan** on the **Applications** page. Pyroshine does not install games for
you.

If Steam is listed but does not launch, check that `/usr/bin/steam` exists and
quit any Steam already running on the host's desktop. For other setups:

- Flatpak Steam: use the [Flatpak recipe](#run-flatpak-steam-inside-pyroshines-compositor).
- NixOS: use its [Steam configuration](NIXOS.md#install-and-configure).
- Other launchers: add a scanner or application on the **Applications** page,
  or see the [configuration reference](CONFIGURATION.md#application). Use
  absolute paths for programs outside the service's `PATH`.

For crashes or launch timeouts, [capture the application's logs](#debug-a-failing-application).

### Close a desktop Steam before streaming Steam

Steam runs once per user: a Steam already open on the host's desktop would
take a streamed launch over and open the game on the host. Pyroshine therefore
refuses the launch while another Steam of the same user runs, and the client
shows "Steam is already running on the host (process N)". Pyroshine never
closes that Steam itself.

Quit it by hand, or edit the existing Steam entry to close it automatically:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
pre_command = [
    ["/usr/bin/bash", "-c", "if pgrep -x steam >/dev/null; then /usr/bin/steam -shutdown &>/dev/null; for i in $(seq 1 30); do ! pgrep -x steam >/dev/null && break; sleep 1; done; fi"],
]
```

This closes the desktop's Steam and waits up to 30 seconds before the stream
starts. A pre command runs on the host, outside the sandbox, so it can stop the
desktop's Steam. An entry with a `pre_command` is not checked for a running
Steam, since its hook runs first. Put the same `pre_command` on the
`type = "steam"` scanner to close a desktop Steam before streamed games too.
See [upstream issue #134](https://github.com/hgaiser/moonshine/issues/134).

To keep the desktop's Steam running instead, give the streamed Steam
[a profile](#use-another-steam-account-in-the-stream).

### Read why a launch or stream failed

Pyroshine reports failures where you can see them:

- **Launch failures** (a missing command, a failed hook, an application that
  exits right away, a port held by another program) are sent to the client,
  which shows them in its error dialog, for example *The application command
  'heroic' was not found*. An application that exits during launch names its
  exit status or signal.
- **Rejected stream settings** (a codec, 4:4:4 or HDR combination the GPU did
  not pass at startup, invalid audio settings) reach Moonlight only as an
  RTSP error code. **Logs → Diagnostics → Recent problems** shows the exact
  request and the profiles that work.
- **Sessions that end unexpectedly** show the cause on **Home**: the
  application's exit status or signal and how long after launch it ended, or
  the encoder failure that stopped the stream.
- **An audio, video or control stream whose port cannot be opened** is named
  with its port. The exact cause is in the service log, as **Cannot set up a
  stream**, or as **Cannot start a stream** when it failed after that:
  `journalctl -u "pyroshine@$USER" -b --no-pager`.

The tray also notifies about these, and **Logs → Session history** keeps each
session's stop reason. **Copy diagnostics** copies the host checks, session,
latest statistics and recent problems as one JSON report; it contains no
keys, PINs or certificates.

### Debug a failing application

Applications discard their output by default. To capture it, edit the
existing entry:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
stdout = "journal"
stderr = "journal"
```

Restart Pyroshine, launch the application again, then read its log. The lines
carry the application's title:

```sh
journalctl -t 'Steam' -e
```

Add `-f` to follow new attempts. The sandbox's own errors (for example a
command that cannot start) go to the same place. Scanners accept
`stdout`/`stderr` too. File output such as `"append:/path/to/log.txt"` and
the other [output names](CONFIGURATION.md#application) also work.

## Input

### Keyboard, mouse or gamepads do not work

Packages and the install script add the input-device rules and load the
`uinput`, `uhid` and `cuse` modules.

1. If the health check reports missing modules, load them:

   ```sh
   sudo modprobe uinput uhid cuse
   ```

2. If access is still denied, check that the rules are installed:
   `/usr/lib/udev/rules.d/60-pyroshine.rules` and `72-pyroshine-isolation.rules`
   for packages, the same names under `/etc/udev/rules.d/` for portable
   installs. NixOS installs them through `services.udev.packages`.
3. After fixing the rules, reload them (or reboot):

   ```sh
   sudo udevadm control --reload-rules
   sudo udevadm trigger
   ```

4. Without an active desktop seat, the user needs the
   [`input` group](INSTALLATION.md#headless-setup). The user's systemd manager
   and the streamed games must have the new group, not only a new shell; log
   out and in, or reboot.

Never make devices world-writable.

In Game Mode the game sees only the stream's gamepads: the sandbox starts it
with an empty `/dev/input`. `72-pyroshine-isolation.rules` gives the stream's
gamepads to the `pyroshine` group instead of the user at the seat; the service
runs with that group, and the health check warns when it does not. To give one
application your own controllers too, set
[`host_gamepads = true`](CONFIGURATION.md#application) on it. Steam Input's
virtual controllers in the stream need `/dev/cuse` (the `cuse` module); the
health check reports it as "uinput proxy". On a kernel without CUSE they use
`/dev/uinput`, and your desktop can see them.

### Use the gyro of a Steam Deck with Moonlight

In the Deck's Game Mode, Steam gives Moonlight only a virtual Xbox pad, which
has no gyro, back buttons or trackpads. To give Moonlight the Deck's own
controller, use Moonlight 6.2 or later and run this once on the Deck, in its
desktop mode:

```sh
flatpak override --user \
  --env=SDL_GAMECONTROLLER_IGNORE_DEVICES=0x28de/0x11ff \
  --env=SDL_GAMECONTROLLER_ALLOW_STEAM_VIRTUAL_GAMEPAD=0 \
  com.moonlight_stream.Moonlight
```

Steam tells the programs it starts to ignore the Deck's own controller. The
first variable replaces that list with Steam's virtual Xbox pad only. The
second makes Moonlight ignore the virtual pad as well; without it the game
sees two controllers.

The stream then gets a [Steam Controller](NATIVE_CONTROLLERS.md) with gyro,
back buttons and trackpads, and Steam's controller layout for Moonlight on the
Deck no longer has an effect in the stream. To undo this, run
`flatpak override --user --reset com.moonlight_stream.Moonlight`, which also
removes your other overrides for Moonlight.

## Stream quality and performance

### Stop high PyroWave bitrates from losing frames on the host

At 1 Gb/s and above, PyroWave keeps the host's network link nearly full. Most
distributions queue outgoing packets with `fq_codel`, which drops packets that
wait more than 5 ms. Frames then go missing before they leave the host, and
the client shows "Slow connection to PC". Pyroshine logs a warning when the
host's network queue dropped packets during a stream:

```sh
journalctl -u "pyroshine@$USER" | grep "network queue dropped"
```

1. Find the interface that reaches your client (shown after `dev`):

   ```sh
   ip route get <client address>
   ```

2. Switch that interface to the `fq` queue. This applies at once and lasts
   until reboot (replace `eno1`):

   ```sh
   sudo tc qdisc replace dev eno1 root fq
   ```

3. To keep it after a reboot, make `fq` the default, then reboot:

   ```sh
   echo 'net.core.default_qdisc = fq' | sudo tee /etc/sysctl.d/90-pyroshine-fq.conf
   ```

Delete that file to return to the distribution's default. A lower bitrate also
helps.

### PyroWave behind a slower switch or adapter

If this PC and your device both have a 2.5 Gb/s port but a 1 Gb/s switch or adapter
lies between them, PyroWave pictures can lose packets there. Pyroshine finds that
slower speed by itself in the first moments of a stream. A few pictures are damaged
until then, and one each time it checks again: a few times in the first quarter of
an hour, then about every ten minutes. To avoid these too, run **PyroWave pace calibration** in
Nightjar's settings at the bitrate you stream with, or set `pyrowave_pacing = "bitrate"`
under `[stream.video]`, which shows each picture some milliseconds later.

### Lower PyroWave latency on a lightly loaded NVIDIA GPU

With only the desktop, a video or a frame-capped game running, an NVIDIA GPU
can stay at idle clocks while it streams, and PyroWave encodes several
milliseconds more slowly. On an RTX 3080 at 1080p60, host latency was 8.5 ms
instead of 3.5 ms. A game that loads the GPU raises the clocks by itself.

To hold the clocks while you stream lighter content, lock the graphics clock
to a value your GPU supports (`nvidia-smi -q -d SUPPORTED_CLOCKS` lists them):

```sh
sudo nvidia-smi -lgc 1710,1710
```

The lock lasts until you reset it or the driver unloads, and the GPU draws more
power meanwhile. Reset it after streaming:

```sh
sudo nvidia-smi -rgc
```

### Match a game's fullscreen resolution to the stream

Set the in-game resolution to the client's resolution, or use borderless or
windowed mode at that size, so frames reach the client without scaling. A
fullscreen game still set to a larger resolution from another client or
monitor is shown whole, scaled down into the stream, and the mouse reaches all
of it, so you can open its settings and change the resolution. Smaller windows
are scaled up. To render at a different internal resolution on purpose, use
[Gamescope](#use-gamescope-with-the-clients-resolution).

### Change networks during a stream

Nightjar keeps a stream when your device gets another address, for example when you unplug
the cable and Wi-Fi takes over. It is on by default, except on mobile data: for that, set
**Seamless network roaming** in Nightjar's settings to **Any network**.

The device must still reach this PC at the address it connected to. A stream you started
with the PC's home address cannot continue outside your home. With a VPN such as Tailscale
or WireGuard, connect to the PC's VPN address: it works everywhere.

If the stream started without encryption at home and the device moves outside, Nightjar
reconnects instead, because Pyroshine then encrypts the stream.

## Bug reports

### Collect a support bundle

Attach a support bundle to a bug report. In the web interface, use
**Logs → Diagnostics → Save support bundle**. From a terminal or over SSH, run
this as the streaming user (without sudo):

```sh
pyroshine diag
```

It writes `pyroshine-diag-<date>-<time>.tar.gz` to the current folder
(`-o <file or folder>` chooses another place). The bundle holds the diagnostic
report, the last two minutes of stream statistics with GPU readings, host and
GPU details, the configuration, the service status and recent log, and
`vulkaninfo --summary`.

Identifying values are replaced: the home directory, user and host names, the
server name, client names and IDs, the IDs and names of profiles, certificate
fingerprints, UUIDs and IP addresses (`<lan-ip-1>`, `<ip-1>`, numbered
consistently). Review the files before sharing.

When the server cannot be reached (it is stopped, older than the command, or
runs as another user), `pyroshine diag` collects what it can itself and lists
what it could not. It also runs the health check, unless a Pyroshine server is
running or you pass `--no-health-check`. `--offline` skips asking the server.

## Optional recipes

These change how games run. Edit the existing application entry rather than
adding a second one with the same title, and restart after changing the
configuration. See the [configuration reference](CONFIGURATION.md) for every
field.

### Use another Steam account in the stream

Give the application a profile: a home folder of its own
(`~/.local/share/moonshine/profiles/<ID>`) with its own `/tmp`. (The prereleases of
0.27 called this a console, and `console` is still read.)

```toml
[[application]]
title = "Steam (Alex)"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
profile = "alex"
```

The first stream starts a new Steam: it downloads its files (about 3 GB) and
asks you to sign in. Sign in within the stream; Steam keeps the login in the
profile. The profile's Steam and the desktop's Steam do not see each other, so
the desktop's Steam can keep running (an application in a profile is not
checked for it).

To list the profile's own games, add a Steam scanner with the same profile:

```toml
[[application_scanner]]
type = "steam"
library = "~/.local/share/Steam"
command = ["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]
profile = "alex"
```

The other scanners take a `profile` too (see
[configuration](CONFIGURATION.md#application_scanner)). A profile that you
only name here has no games at first and downloads its own. To let it play the PC's
installed games, set its **Shared games** on the web interface's **Profiles** page
(see [share this PC's games with
profiles](MANAGEMENT.md#share-this-pcs-games-with-profiles)). Steam lets one account play
one game at a time.

#### Give a device its own Steam account

1. In the web interface, open **Profiles** and [create a profile](MANAGEMENT.md#create-a-profile),
   for example `Alex`.
2. Select **Choose devices** on its card, tick the device and select **Save**.
   Devices with the same profile share one Steam.
3. Start Steam or a Steam game from the device, and sign in within the stream, as above.

Good to know:

- The profile takes the place of the **Main profile**, which is the PC's own Steam with the PC's
  other applications and Desktop Mode. To let the device have both, tick **Keep the Main profile, too**. See
  [what a device sees](MANAGEMENT.md#choose-the-devices-of-a-profile).
- Only Steam and its games run in the device's profile. An application with a `profile` in
  the configuration keeps that one, and the web interface's **Play** page always uses the
  Main profile.
- A profile that does not use the PC's installed games has none at first, so start **Steam** in it
  first.
- A device with several profiles [asks which one to use](MANAGEMENT.md#choose-a-profile-when-a-game-starts)
  when a game starts that more than one of them has.
- Non-Steam games added to the PC's Steam are not in the profile.
- A running game keeps its account. When a device that does not have the game's profile
  continues it, Nightjar says so. Quit the game and start it again to change the account.
- A `pre_command` that closes the desktop's Steam still runs. You do not need it for a
  profile.
- Steam must be installed for the whole PC, as packages do. A Flatpak installed with
  `--user` is in your home folder, where the profile cannot see it.

#### Delete a profile

When you take a profile from a device or revoke the device, the profile stays on
this PC with its sign-in and saves; choose the device again to go on using it. To delete it with
everything in it, use **Delete** on its card under **Profiles**. See [change, reset or
delete a profile](MANAGEMENT.md#change-copy-reset-or-delete-a-profile).

### Leave a Steam stream from Steam's power menu

With `-steamos3` in the Steam command (the default), Steam's power menu offers
**Switch to Desktop**. Choosing it closes Steam, which ends the session: Steam
runs Pyroshine's `steamos-session-select`, which the sandbox puts first in
`PATH`. Without `-steamos3`, Steam looks for that program in its own runtime
and nothing happens.

### Prevent the host from suspending while streaming

The `pyroshine@` service and the [NixOS](NIXOS.md#headless-input-and-sleep)
module run with the `pyroshine` group and keep the host awake during streams
automatically. When you start the server yourself, join the group, then log
out and in:

```sh
sudo usermod -aG pyroshine "$USER"
```

Manual installs also need the shipped polkit rule and group; see
[install your build](BUILDING.md#install-your-build).
Without them the health check warns and the host may suspend, but streaming
works. To turn sleep inhibition off, set this at the top of the configuration:

```toml
inhibit_sleep = false
```

### Copy and paste between a device and a game

In Game Mode, Nightjar can share its clipboard with the applications of the
session, for example to paste a password or a chat link:

1. In the web interface, select **Clients → Permissions** and turn on **Clipboard**
   for the device.
2. In Nightjar's settings, turn on **Clipboard sync**, and start the stream again.

What you copy on one side can then be pasted on the other. Images up to 64 KB are
shared the same way; larger ones, up to 16 MB, with the clipboard buttons in
Nightjar's Control Center. Nightjar for Android has only the buttons with
Pyroshine. Only allow devices you trust: they see everything that
is copied in the session. Desktop Mode does not share its clipboard.

### Run commands on the PC from a device

Nightjar's stream menu can run commands that you name, for example to lock the
screen or switch a monitor off:

1. In the web interface, open **Settings → General → PC commands**, add a name and
   a command, save, and restart Pyroshine. Or in `config.toml`:

   ```toml
   [[stream.control.command]]
   name = "Lock the screen"
   command = ["loginctl", "lock-sessions"]
   ```

2. Under **Clients → Permissions**, turn on **Run PC commands** for the device.
3. During a stream, open Nightjar's Control Center and select **PC → PC commands**.

A command runs as your user outside the game's sandbox, with your desktop
session's sound and notifications, and without a shell. For shell syntax, use
`["sh", "-c", "..."]`. A device sees and runs only what is named here. The log
says when each command ran and how it ended.

### Turn the PC off from a device

Nightjar can put the PC to sleep, hibernate it, restart it or shut it down from
its PCs page. Both steps are needed:

1. Once per PC, let Pyroshine do it:

   ```sh
   sudo install -m644 /usr/share/pyroshine/51-pyroshine-power.rules /etc/polkit-1/rules.d/
   ```

   Portable installs have the file in `/opt/pyroshine/share/pyroshine`; on NixOS,
   see [headless input and sleep](NIXOS.md#headless-input-and-sleep).
2. In the web interface, select **Clients → Permissions** and turn on **Sleep,
   restart and shut down** for the device.

The rule also covers applications in Game Mode, such as Steam and its power
menu. Whoever may stream can then turn the PC off there, with or without the
permission. To take it back, delete
`/etc/polkit-1/rules.d/51-pyroshine-power.rules`.

Nothing happens while a game or stream is running on the PC, while another
program holds it back (an update, for example), or while another user is logged
in. To wake the PC again, turn on Wake-on-LAN in its firmware and network settings.

### Run games in high-performance mode

Install [GameMode](https://github.com/FeralInteractive/gamemode), then set
each game's Steam launch option:

```sh
gamemoderun %command%
```

Use it for games, not for Steam's own application command: Steam can pass its
`LD_PRELOAD` to child processes and break the launch. Check the daemon with
`gamemoded -t`. If your package requires the `gamemode` group, join it and log
out and in:

```sh
sudo usermod -aG gamemode "$USER"
```

### Use Gamescope with the client's resolution

Install Gamescope and set the game's Steam launch option:

```sh
pyroshine-gamescope -- %command%
```

`pyroshine-gamescope` ships with Pyroshine (also as `moonshine-gamescope`). In
a stream it runs the game in fullscreen Gamescope at the client's resolution
and frame rate; outside a stream it runs the game unchanged, so the same
launch option works on the desktop. Extra Gamescope arguments go before the
`--`, for example `pyroshine-gamescope --hdr-enabled -- %command%`. In an
application's `command`, use `["pyroshine-gamescope", "--", "/path/to/game"]`.
If the command is not found, use its full path:
`/usr/bin/pyroshine-gamescope` (packages) or
`/opt/pyroshine/bin/pyroshine-gamescope` (portable).

The wrapper runs the following command, which you can write out yourself to
change it:

```sh
/usr/bin/gamescope -f -W "$MOONSHINE_CLIENT_WIDTH" -H "$MOONSHINE_CLIENT_HEIGHT" -w "$MOONSHINE_CLIENT_WIDTH" -h "$MOONSHINE_CLIENT_HEIGHT" -r "$MOONSHINE_CLIENT_FRAMERATE" -- %command%
```

Pyroshine sets these variables for streamed applications and their children.
`-W`/`-H` set the output size, `-w`/`-h` the game's render size, and `-r` the
refresh rate. Smaller render sizes upscale; larger ones supersample. For 1.5×
supersampling:

```sh
/usr/bin/gamescope -f -W "$MOONSHINE_CLIENT_WIDTH" -H "$MOONSHINE_CLIENT_HEIGHT" -w $((MOONSHINE_CLIENT_WIDTH * 3 / 2)) -h $((MOONSHINE_CLIENT_HEIGHT * 3 / 2)) -r "$MOONSHINE_CLIENT_FRAMERATE" -- %command%
```

Outside a stream these variables are absent, so give fallbacks such as
`${MOONSHINE_CLIENT_WIDTH:-2560}` in a hand-written command. Gamescope can also
help with focus or scaling problems.

### Run Flatpak Steam inside Pyroshine's compositor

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

The separate D-Bus session stops the host's portals from moving Flatpak to
the physical desktop, so Pyroshine's display and audio stay in effect. Quit
any running Flatpak Steam before starting the stream.

### Run Flatpak Bottles or Faugus Launcher inside Pyroshine's compositor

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

### Run a desktop environment for a full remote desktop

To stream your signed-in desktop itself, use [Desktop Mode](DESKTOP_MODE.md).
To start a separate desktop session inside the stream instead, add your
installed desktop as an application, for example Plasma:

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

Run a nested compositor as a Wayland client, not an X11 client. Pyroshine
gives a Wayland window the stream's resolution, but keeps an X11 window at the
size it asks for and scales it, as it does for games. COSMIC's compositor uses
its X11 backend when `DISPLAY` is set, and its X11 window asks for 1280x800, so
the desktop would stay at that size; `COSMIC_BACKEND = "winit"` selects its
Wayland backend. Other nested compositors, such as `/usr/bin/sway`, work the
same way.

Sign out of the local Plasma session first: two full sessions of one user
conflict through D-Bus and user services. The packaged service provides the
runtime directory and session bus, so Plasma needs no extra wrapper.

`output_scale` is optional (default `1.0`). It changes the logical desktop
size while the stream keeps the client's physical resolution. Stop and
relaunch the application after changing it. Use this setting rather than
`kscreen-doctor` inside the stream or `QT_SCALE_FACTOR`, which can give
mismatched geometry or clipped panels.

This starts the desktop of a user who is already signed in. A display manager
or login screen cannot run as a streamed application.

A desktop that runs this way has the limits of the application sandbox:

- Tasks that need an administrator do not work, such as `sudo` or a
  system-wide Flatpak installation. The sandbox does not let programs gain
  rights, and there is no password prompt. Do them outside the stream, for
  example over SSH. Flatpak installations with `--user` are not affected.
- Flatpak applications cannot use the document portal, which hands them
  files outside their own folders. Give the application the folder instead,
  for example `flatpak override --user --filesystem=~/Documents <application>`.
- KDE Plasma's settings show no mouse or touchpad, because the client sends
  the input. Change the pointer speed on the client.
