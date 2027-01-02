# config.toml reference

This reference covers every setting deserialized from `config.toml`. Defaults
and required fields follow the Rust configuration types in
[config.rs](../moonshine-core/src/config.rs) and their nested types.
Environment variables and client-negotiated stream parameters are separate
from this file.

## Common settings

| To change | Setting |
| --- | --- |
| The host name clients show | [`name`](#top-level-settings) |
| Whether new clients may pair | [`webserver.enable_pairing`](#webserver) |
| Streaming ports | [`[webserver]`](#webserver), [`[stream]`](#stream) and its [video](#streamvideo), [audio](#streamaudio) and [control](#streamcontrol) tables |
| Opening the web interface to other devices | [`[management]` `address` and `tls`](#management) |
| Which encoder H.264/HEVC/AV1 use | [`stream.video.encoder`](#streamvideo) |
| Pacing or PyroWave queue | [`stream.video.pyrowave_pacing` and `pyrowave_queue`](#streamvideo) |
| Periodic statistics in the log | [`stream.video.log_stats`](#streamvideo) |
| Audio bitrate or the client microphone | [`[stream.audio]`](#streamaudio) |
| Controller type or the Home-button shortcut | [`[stream.control.gamepad]`](#streamcontrolgamepad) |
| The GPU on a multi-GPU host | [`compositor.gpu`](#compositor) for Game Mode, [`desktop.gpu`](#desktop) for Desktop Mode |
| HDR, VRR capture or the keyboard layout | [`[compositor]`](#compositor), [`[compositor.keyboard]`](#compositorkeyboard) |
| Applications and launchers | [`[[application]]`](#application), [`[[application_scanner]]`](#application_scanner), [`[library]`](#library) |
| Streaming the signed-in desktop | [`[desktop]`](#desktop) |
| Capping game frame rates | [`[frame_limit]`](#frame_limit) |
| Session history | [`[history]`](#history) |
| Extra devices, hidden paths and the stop timeout of the application sandbox | [`[sandbox]`](#sandbox) |
| Which games profiles share, and where their changes go | [`[profiles]`](#profiles) |
| Where the file lives | [File location and loading](#file-location-and-loading) |

## File location and loading

The CLI reads `$XDG_CONFIG_HOME/moonshine/config.toml` when `XDG_CONFIG_HOME` is
set and nonempty, otherwise `~/.config/moonshine/config.toml`. You can pass a
custom file as a positional argument:

```sh
pyroshine /absolute/path/config.toml
```

For a normal native/portable Steam setup, the generated defaults are enough;
you do not need to create application entries before the first stream.

If the file does not exist, Pyroshine creates it with defaults. It reads the file
at startup; restart the server after edits. Invalid TOML or missing required
fields prevents startup. Unknown fields are not rejected by the current parser,
so check spelling carefully. A setting that an earlier version had is ignored too, and the
log names it.

The [web interface](MANAGEMENT.md#settings) edits every setting below. It validates
the whole configuration before saving, changes only the settings you edit
(keeping comments, formatting and unrelated entries), refuses to overwrite a
file changed since it was loaded, and replaces the file atomically. Saving does
not reload the configuration; restart the server to apply it (the web
interface's **Restart now** does). `[[application]]`,
`[[application_scanner]]` and `[library]` are edited on its **Applications**
page.

The packaged systemd unit explicitly passes `/home/<user>/.config/moonshine/config.toml`.
To use another location, run `sudo systemctl edit "pyroshine@$USER"` and add
an override (replace the path with the streaming user's file):

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/pyroshine /absolute/path/config.toml
```

For the portable install use `/opt/pyroshine/bin/pyroshine` instead.
Then restart the service. Changing the config location does not automatically
move certificates or pairing state. Certificate defaults still use
`$HOME/.config/moonshine`; pairing state uses the data directory under
`moonshine` (`~/.local/share/moonshine` by default).

## TOML structure and defaults

Top-level keys must appear before any `[table]` or `[[array_of_tables]]` header.
A table header changes the scope of subsequent keys. Applications and scanners
are arrays of tables; repeat their headers to add entries.

Omitted top-level settings generally use defaults; scanners are the exception
described below. Most nested tables also default their
individual fields, with one exception: if `[webserver]` is present, `port`,
`port_https`, `certificate`, and `private_key` are required. Only
`enable_pairing` can be omitted from that table.

A newly generated file contains a Steam Big Picture entry and a Steam scanner
using `$HOME/.local/share/Steam` and
`["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]`.
When reading an existing file, omitting `application` supplies the Steam entry,
but omitting `application_scanner` gives an empty scanner list. Keep or explicitly
add the Steam scanner if you want discovery in a hand-written file.
Explicit arrays replace the corresponding lists. Use `application = []` or
`application_scanner = []` at the top of the file to disable them.

A minimal file with one explicit application and no scanner:

```toml
name = "Pyroshine"
application_scanner = []

[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
```

## Top-level settings

| Setting | Type / default | Effect |
| --- | --- | --- |
| `name` | string, `"Pyroshine"` | Host name shown to clients and advertised through discovery. |
| `address` | string, `"0.0.0.0"` | Bind address for web and stream listeners. `0.0.0.0` is IPv4; `::` enables dual-stack IPv4/IPv6. |
| `inhibit_sleep` | boolean, `true` | Ask logind to block suspend while streaming. Requires the shipped polkit rule and `pyroshine` group access; the packaged service grants that group. Failure logs a warning and does not prevent streaming. |
| `application` | array of tables, Steam entry | Static applications exposed to clients; see below. |
| `application_scanner` | array of tables, Steam scanner in generated config; `[]` if omitted from an existing file | Discover installed applications and keep them current while Pyroshine runs; see below. |
| `library` | table | How discovered applications follow installs and removals; see [`[library]`](#library). |
| `webserver` | table | HTTP/HTTPS ports, pairing, and TLS files. |
| `stream` | table | RTSP, timeout, video, audio, and control settings. |
| `compositor` | table | GPU, capture, HDR, window focus, and keyboard settings. |
| `frame_limit` | table, off | Optional frame limiting of launched games; see [`[frame_limit]`](#frame_limit). |
| `sandbox` | table | The sandbox every Game Mode application runs in; see [`[sandbox]`](#sandbox). |
| `profiles` | table | What profiles, each with a home folder of its own, share; see [`[profiles]`](#profiles). |

## `[webserver]`

[Source](../moonshine-core/src/webserver/config.rs). Omit the entire table to use
all defaults, or provide all four required fields when defining it:

```toml
[webserver]
port = 47989
port_https = 47984
enable_pairing = true
certificate = "$HOME/.config/moonshine/cert.pem"
private_key = "$HOME/.config/moonshine/key.pem"
```

| Setting | Type / default when table is omitted | Effect |
| --- | --- | --- |
| `port` | integer, `47989` | HTTP GameStream API port (TCP). Required in an explicit table. |
| `port_https` | integer, `47984` | HTTPS GameStream API port (TCP). Required in an explicit table. |
| `enable_pairing` | boolean, `true` | Allow new clients to pair. Set `false` after pairing to disable new pairings. |
| `certificate` | path string, `$HOME/.config/moonshine/cert.pem` | TLS certificate file, created if needed. Required in an explicit table. Supports `~` and environment-variable expansion. |
| `private_key` | path string, `$HOME/.config/moonshine/key.pem` | TLS private key file, created if needed. Required in an explicit table. Supports `~` and environment-variable expansion. Keep it private. |

Changing ports may require corresponding client and firewall changes. Keep
listeners accessible only over a trusted LAN or VPN. Startup refuses a
configuration in which a listener port is 0 (clients are told these ports, so
they must be fixed), two TCP listeners (`webserver.port`,
`webserver.port_https`, `stream.port`) or two UDP listeners
(`stream.video.port`, `stream.audio.port`, `stream.control.port` and, while the
microphone is on, `stream.audio.microphone_port`) share a port, `[stream].timeout` is outside 1–86400, `[stream].pause_after_disconnect_secs` or `close_after_disconnect_secs` is above 86400, or whose `address` is not an IP
address. The web interface's settings editor applies the same checks.

Pair through the [web interface](MANAGEMENT.md#pair-a-client) or
[from a terminal](MANAGEMENT.md#pair-from-a-terminal). See
[Security administration](SECURITY_ADMINISTRATION.md) for request lifetimes,
identity recovery and revocation.

## `[management]`

[Source](../moonshine-core/src/management/web/mod.rs). The
[web management interface](MANAGEMENT.md): a separate listener from the
GameStream ports, with its own administrator sign-in.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `enabled` | boolean, `true` | Serve the web interface. Without it, pair with `pyroshine pair`; the tray can still end a session and show notifications, but its pages do not open. |
| `address` | IP string, `"127.0.0.1"` | Listen address. Loopback keeps it on the host; reach it through an SSH tunnel. Any other address (for example `"0.0.0.0"` or `"::"` for all) requires `tls = true`. |
| `port` | integer, `47990` | TCP port. Must differ from the GameStream TCP ports. |
| `tls` | boolean, `false` | Serve HTTPS. Required for a non-loopback `address`. |
| `certificate` | optional path | PEM certificate for HTTPS. Defaults to `[webserver] certificate` (self-signed: browsers warn until you accept it). |
| `private_key` | optional path | Private key for `certificate`; set both or neither. |
| `allowed_hosts` | list of strings, `[]` | Further host names browsers may use (`name` or `name:port`), for example `["streambox.lan"]`. IP addresses and `localhost` always work; other names are refused to defeat DNS rebinding. |
| `browser_streaming` | boolean, `true` | Let the web interface's **Play** page stream to the browser over WebTransport on `port` over UDP (open that UDP port in the firewall for other devices). Chrome, Edge and Firefox; the page must be reached as `localhost`/`127.0.0.1` or over HTTPS. See [streaming in the browser](MANAGEMENT.md#play-in-the-browser). |
| `tray` | boolean, `true` | Show the [desktop tray](MANAGEMENT.md#desktop-tray) while you are signed in to a desktop. The service starts and stops it with your desktop session; headless hosts never start it. |

```toml
[management]
address = "0.0.0.0"
tls = true
allowed_hosts = ["streambox.lan"]
```

Startup logs **Web management interface not started** with the reason when
the listener cannot start (invalid settings, port in use, unreadable
certificate); streaming still works. An address that the PC does not have yet,
such as a VPN's at boot, is no error: the log says so, and the interface can be
reached as soon as the address is there. The administrator password is not a
setting: set it with `pyroshine web setup`.

## `[history]`

[Source](../moonshine-core/src/management/history.rs). The
[session history](MANAGEMENT.md#session-history), stored in
`~/.local/share/moonshine/history.sqlite3`.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `enabled` | boolean, `true` | Record sessions. |
| `retention_days` | integer, `90`; `1`–`3650` | Remove sessions older than this. |
| `max_sessions` | integer, `1000`; `10`–`100000` | Keep at most this many sessions; the oldest go first. |
| `record_client_address` | boolean, `true` | Store each session's client IP address and the name you gave that client. |

Only host-side measurements are recorded; no keys, PINs, credentials or stream
contents. Writing never delays a stream: when storage fails (full or read-only
disk) the web interface reports it and the stream continues. A damaged database
is moved aside (`history.sqlite3.corrupt-<time>`) and a new one started.

## `[stream]`

[Source](../moonshine-core/src/session/stream/mod.rs).

| Setting | Type / default | Effect |
| --- | --- | --- |
| `port` | integer, `48010` | RTSP negotiation listener port (TCP). |
| `lan_encryption_mode` | integer 0–2, unset (effective `0`) | LAN encryption policy. |
| `wan_encryption_mode` | integer 0–2, unset (effective `1`) | WAN encryption policy. |
| `timeout` | integer from 1 to 86400, `60` | Seconds the streaming client may go without a control ping before it is treated as disconnected: its held input is released and media delivery pauses, as for a clean disconnect. The session and application keep running until a resume or an explicit quit, unless one of the next two settings is on. |
| `pause_after_disconnect_secs` | integer from 0 to 86400, `0` | Seconds after the client disconnected until the application is [paused](CLIENT_INTEGRATION.md#pausing-the-game); it runs again for the next stream. `0` never pauses it. Works with every client. A lost connection counts as a disconnect only after `timeout`. A paused application uses no CPU or GPU time, but online games lose their connection and downloads stop, also Steam's. Game Mode only, and it needs a delegated cgroup, as the packaged service has. |
| `close_after_disconnect_secs` | integer from 0 to 86400, `0` | Seconds after the client disconnected until the application is closed and the session ended, unless a client streams it again. `0` never ends it. The application is asked to exit, as when a client quits it, so progress it has not saved may be lost. A lost connection counts as a disconnect only after `timeout`. With `pause_after_disconnect_secs` as well, both count from the disconnect; a paused application runs again first, so that it can exit by itself. Game Mode only: Desktop Mode has `[desktop].disconnect_grace_secs`. |
| `launch_curtain` | boolean, `false` | Let Nightjar [cover the stream](CLIENT_INTEGRATION.md#launch-curtain) with the game's cover until the game's window is in front. Game Mode only. Takes effect after a restart. |
| `video` | table | Video transport settings below. |
| `audio` | table | Audio transport settings below. |
| `control` | table | Control transport and gamepad settings below. |

The policies follow Sunshine: `0` does not advertise video encryption, `1`
negotiates it when supported, and `2` requires encrypted RTSP, audio and video.
Audio remains independently negotiable in modes `0` and `1`. Control and the
optional microphone retain their existing encrypted transport. Clients advertising
`corever >= 1` use authenticated AES-128-GCM RTSP in every mode; older clients
use plaintext RTSP only when policy permits it. The policy is selected from the
actual peer IP on launch and resume, including IPv4-mapped IPv6. Loopback,
RFC1918, CGNAT, link-local IPv4, ULA and Sunshine's IPv6 link-local range are
LAN. Unlike Sunshine, a global IPv6 address on a prefix of `/64` or longer that
one of the host's interfaces holds is also LAN: home networks hand out such
prefixes, and a client on the same network would otherwise get WAN encryption
(the client then requests video encryption, which costs AES-GCM on every
PyroWave packet). Other addresses are WAN. A NAT or VPN can make a remote
client appear local.
The browser transport is separate and is not changed by these options.

To reject unencrypted WAN sessions, use `wan_encryption_mode = 2`. To disable
video encryption everywhere, set both modes to `0`. A configuration from before
0.24 that has `video.encrypt = true` and no LAN mode still gets LAN mode `1`. A
new remote input key is required for every encrypted RTSP handshake, including
resume. Reusing an already admitted AES key is rejected before the session
changes, even with a different `rikeyid`. Client RTSP counters are checked
after authentication; host nonce allocation remains monotonic. See
[Security](SECURITY_ADMINISTRATION.md#stream-encryption) for the bounded key
history and the limits of these protections.

Do not expose Pyroshine directly to the public internet. Use a VPN and restrict
the firewall to trusted networks: encryption does not remove the risks of
exposing the GameStream listeners, and media/discovery headers are not all
encrypted or authenticated.

### `[stream.video]`

[Source](../moonshine-core/src/session/stream/video/config.rs).

| Setting | Type / default | Effect |
| --- | --- | --- |
| `port` | integer, `47998` | Video listener port (UDP). |
| `fec_percentage` | integer (0–255), `20` | Parity protection as a percentage of data packets in fixed mode; initial percentage in auto mode. Actual wire protection depends on packet counts and protocol limits. |
| `fec_mode` | string, `"fixed"` | `off` disables parity, including client-requested minimums; `fixed` uses the configured percentage; `auto` raises parity as soon as the client reports a block it could not recover, holds it for a few seconds after loss, and lowers it on a clean link; automatic parity fits inside the stream's bitrate instead of adding to it (see [FEC policy](PYROWAVE.md#fec-policy)). |
| `fec_min_percentage` | integer (0–255), `0` | Lower bound for auto FEC. |
| `fec_max_percentage` | integer (0–255), `25` | Upper bound for auto FEC. Use a value at least as large as the minimum; the controller raises a smaller maximum to the minimum. |
| `adaptive_bitrate` | boolean, `false` | Lower the video bitrate while the network to the client cannot carry it, and raise it again afterwards. Needs a client that reports when packets arrive (Nightjar), which then stops doing so itself. A bitrate chosen during the stream ends it for that stream. See [adapting to the network](CLIENT_INTEGRATION.md#adapting-the-bitrate-to-the-network). |
| `pyrowave_queue` | string, `"auto"` | Queue selection and global priority for PyroWave. `"auto"` selects graphics; on AMD it selects the async compute queue, except for a picture that Pyroshine composites itself and hands over before it is drawn, which stays on graphics. Both run at normal (`MEDIUM`) priority. `"graphics"` selects graphics at normal priority. `"compute"` requests the async compute queue at `HIGH` global priority, which needs `CAP_SYS_NICE` on AMD; without it, compute runs at normal priority, and the library falls back to graphics when compute is unavailable. |
| `pyrowave_pacing` | string, `"auto"` | How fast PyroWave frames are sent. A frame shows only once all of it arrived. `"bitrate"` spreads each frame across the time its size represents at the stream bitrate: safe on any path, but up to most of a frame interval of latency below the link's capacity. `"link"` sends it at 80% of the slower known wired link (the host's, and the client's when it reports one), never slower than the bitrate. `"auto"` uses link pacing only when both ends report wired Ethernet, which Nightjar does; Wi-Fi, VPN and other clients get bitrate pacing. Both send at the pace that Nightjar's **PyroWave pace calibration** measured, once you ran it. If a slower hop between two wired ends (a 1 GbE switch uplink, a powerline adapter) drops PyroWave frames, they slow down to its speed by themselves; `"bitrate"` avoids the few damaged pictures until then. H.264, HEVC and AV1 frames are sent at 80% of the slower link, too, when both ends report wired Ethernet on the same local network and the client reports a receive buffer of at least 1 MiB; `"bitrate"` turns that off, and they then always go at a multiple of the bitrate. See [PyroWave pacing](PYROWAVE.md#transport-pacing-and-diagnostics) and [the other codecs](PIPELINE_OPTIMIZATION.md#pace-of-h264-hevc-and-av1-on-a-known-link). |
| `encoder` | string, `"auto"` | Encoder implementations for H.264/HEVC/AV1. `"auto"` uses Vulkan Video for every profile it encodes on the capture GPU and VA-API, then NVENC, for the profiles it cannot (for example on Intel GPUs, whose Mesa driver has no Vulkan Video encoder). `"vulkan"`, `"vaapi"` or `"nvenc"` use only that one; profiles it cannot encode are not offered. The startup check decides each profile's encoder, so a change takes effect after a restart. Desktop Mode has its own setting, [`desktop.encoder`](#desktop). See [GPU compatibility](GPU_COMPATIBILITY.md). |
| `conversion_queue` | string, `"auto"` | Queue for the H.264/HEVC/AV1 RGB-to-YCbCr conversion. `"auto"` and `"compute"` use the device's dedicated compute family when it has one (otherwise graphics); `"graphics"` uses the graphics family. Normal queue priority in all modes. |
| `log_stats` | boolean, `true` | Emit five-second capture, pipeline, transport, DMA-BUF, runtime/CPU/memory/fd summaries. `false` skips diagnostic accumulation and process sampling; benchmark statistics and operational warnings/errors remain available. |
| `max_packet_size` | nonnegative integer, `0` | Cap the client-requested stream packet size in bytes. `0` disables the cap; caps below `200` are ignored with a warning. Smaller client requests are honored. With video encryption the cap also covers the 32-byte encryption prefix, keeping the same on-wire size. A cap also limits [jumbo packets](CLIENT_INTEGRATION.md#jumbo-packets); at 1400 or less there are none. |
| `fec_threads` | nonnegative integer, `0` | Threads that compute error-correction parity for large video frames, per stream. `0` uses a quarter of the host's CPU threads (as limited by affinity and cgroups), at least 1 and at most 4. A larger value is capped at the host's thread count. Takes effect on the next stream. More threads shorten packetization of high-bitrate 4K frames but wake more cores; on a 16-thread CPU four were as fast as sixteen at half the CPU time. |

To silence periodic streaming statistics, add this to the existing video table
and restart Pyroshine (set it to `true` to enable them again):

```toml
[stream.video]
log_stats = false
```

This setting controls diagnostic output and collection. It does not alter GPU
encoding, capture cadence, bitrate, FEC, or transport behavior.

Auto FEC clamps its initial `fec_percentage` to the configured minimum/maximum.
A client may [choose its own error correction](CLIENT_INTEGRATION.md#error-correction-chosen-by-the-client)
for H.264, HEVC and AV1.
[Play in the browser](MANAGEMENT.md#play-in-the-browser) follows `fec_mode` too, but the browser reports no losses:
with `auto` it gets that initial percentage for the whole stream, taken off the bitrate once.
FEC adds bandwidth overhead; it does not replace a reliable network connection.

`max_packet_size` is a stream size, not an interface MTU. The UDP payload has
16 additional bytes of stream overhead. For example, an IPv4 path with MTU
1420 can use `1376` (1420 − 20 IP − 8 UDP − 16 stream overhead). IPv6 and other
tunnels have different overheads. See [PyroWave transport details](PYROWAVE.md).
An encrypted video stream spends 32 bytes of each packet on the encryption
prefix (Moonlight already announces a correspondingly smaller packet size), so
the cap is applied to the remaining payload and the datagram size is unchanged.
Requests whose datagram would exceed one UDP payload (65507 bytes) are rejected.

### `[stream.audio]`

[Source](../moonshine-core/src/session/stream/audio/config.rs).

| Setting | Type / default | Effect |
| --- | --- | --- |
| `port` | integer, `48000` | Audio listener port (UDP). |
| `quality` | string, `"standard"` | Opus bitrate of stereo and normal-quality surround audio: `standard`, `high` or `maximum` (table below). |
| `opus_complexity` | integer, `10` | Opus encoder complexity from `0` to `10`. Lower values use less host CPU; values outside this range are rejected. |
| `night_mode` | boolean, `false` | Streams start with night mode: quiet sounds such as speech come up and loud ones go down. Nightjar can switch it for its own stream. |
| `headphone_surround` | boolean, `false` | Stereo streams start with headphone surround: applications play in 7.1, which is placed around a headphone listener. Off, or for a client that asks for surround itself, nothing changes. Nightjar can switch it for its own stream. |
| `microphone` | boolean, `true` | Let clients send their microphone (Nightjar's **Send microphone to the PC**). The client turns it on; nothing is received otherwise. Game Mode applications get it as the default input device; in Desktop Mode, choose **Pyroshine client microphone** as the input. |
| `microphone_port` | integer, `48001` | Microphone listener port (UDP), used while `microphone` is on. |

For example, set complexity to `6` to reduce encoding CPU use:

```toml
[stream.audio]
opus_complexity = 6
```

| Layout | `standard` | `high` | `maximum` |
| --- | --- | --- | --- |
| Stereo | 96 kbit/s | 256 kbit/s | 512 kbit/s |
| 5.1 | 256 kbit/s | 512 kbit/s | 768 kbit/s |
| 7.1 | 450 kbit/s | 768 kbit/s | 1024 kbit/s |
| 7.1.4 | 600 kbit/s | 850 kbit/s | 1056 kbit/s |

Every Moonlight-compatible client decodes these bitrates; only the bitrate
changes, not the stream layout. A client that requests GameStream high-quality
surround (Moonlight does at 15 Mbit/s and above) gets its fixed 1536 kbit/s 5.1, 2048 kbit/s 7.1 or 2112 kbit/s 7.1.4 layout instead. A client that
asks for lossless sound (**Audio passthrough** in Nightjar) gets PCM instead of Opus.

Channel count, resolution, FPS, bitrate, and video codec are negotiated with the
client; they are not additional `config.toml` settings. Audio supports 5/10 ms
packets. Opus bitrate is bounded by Moonlight’s 1400-byte packet limit,
including encryption and FEC overhead; high-quality surround at 10 ms is limited
to 1,088,000 bits/s.

### `[stream.control]`

[Source](../moonshine-core/src/session/stream/control/mod.rs).

| Setting | Type / default | Effect |
| --- | --- | --- |
| `port` | integer, `47999` | Control/input listener port (UDP). |
| `gamepad` | table | Virtual controller and Home-button settings below. |
| `command` | array of tables, `[]` | Commands that a client with the permission may [run on this PC](TIPS.md#run-commands-on-the-pc-from-a-device). Each has a `name` (up to 64 characters) that the client shows, and a `command` array: the program and its arguments, without a shell. At most 64. |

### `[stream.control.gamepad]`

[Source](../moonshine-core/src/session/stream/control/input/gamepad.rs).

The `touchpad_*` settings apply only in Game Mode. Desktop Mode always forwards
native touchpad input and disables the mode shortcut. The Apple GameController
workaround applies to both modes.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `emulation` | string, `"auto"` | Select `auto`, `xbox` (Xbox Wireless Controller), `xbox_elite` (Xbox Elite Wireless Controller Series 2), `dualshock4`, `dualsense`, `dualsense_edge`, `switch_pro`, `steam_controller_classic` (2015), `steam_controller` (2026) or `steam_deck`. An explicit model takes precedence over client metadata. |
| `sony_transport` | string, `"bluetooth"` | Select `bluetooth` or `usb` for the virtual DUALSHOCK 4, DualSense, or DualSense Edge, including in Auto. Set `gamepad_sony_transport` to override it for one application. |
| `xbox_fallback` | string, `"xbox"` | In Auto, select `xbox` (Xbox Wireless Controller) or `xbox_elite` (Xbox Elite Wireless Controller Series 2) for generic Xbox announcements. An explicit Elite announcement takes precedence. |
| `playstation_fallback` | string, `"dualsense"` | In Auto, select `dualsense`, `dualshock4` or `dualsense_edge` for generic PlayStation announcements. An explicit DualSense Edge announcement, or a DualSense or DUALSHOCK 4 that Nightjar names, takes precedence. |
| `motion_profile` | string, `"dualsense"` | In Auto, select `dualsense`, `dualsense_edge`, `dualshock4`, `switch_pro`, `steam_controller` (2026) or `off` (Xbox Wireless Controller) for an unknown controller with a gyroscope or accelerometer. Unknown controllers without motion use Xbox Wireless Controller. |
| `touchpad_mode` | string, `"native"` | Native controller input (`native`), mouse only (`mouse`), or both (`both`). See [using a touchpad as a mouse](NATIVE_CONTROLLERS.md#use-a-controller-touchpad-as-a-mouse). |
| `touchpad_options_switch` | string, `"disabled"` | Select `disabled`, `share`, `options` or `l3_r3`. Hold the selected button or chord for 500 ms to advance through `native`, `mouse` and `both`, starting from the configured mode. Release the shortcut buttons before switching again. The selection persists for that controller slot across reconnects to the same session. Shortcut buttons keep their regular game actions. Existing `"off"` and `"on"` values mean `"disabled"` and `"options"`. |
| `touchpad_scroll` | string, `"on"` | Move two fingers on the controller touchpad to scroll vertically or horizontally when mouse routing is active. Set to `"off"` to disable scrolling. |
| `touchpad_sensitivity` | integer percentage, `100` | Relative pointer and scroll speed in the mouse modes, from 25 to 400. |
| `touchpad_tap`, `touchpad_press` | strings, `"on"` | Enable or disable tap-to-click and physical press-to-click independently with `"on"` or `"off"`. Press-and-hold supports dragging. |
| `touchpad_two_finger`, `touchpad_corner` | strings, `"on"` | Select right-click for two contacts or the lower-right corner. Turn each gesture off independently with `"off"`. |
| `home_button` | table | Intentional Home/Guide shortcut below. |

Existing configurations can still use `nintendo` for Nintendo Switch Pro
Controller and `playstation` for DualSense with explicit Edge preservation.
See [native controllers](NATIVE_CONTROLLERS.md) for what Auto can identify.

Set the [Apple GameController workaround](NATIVE_CONTROLLERS.md#playstation-options-at-connection)
in the paired client's settings. The old `moonlight_tvos_workaround` key in
this table is deprecated and still supplies a default for existing configurations.

### `[stream.control.gamepad.home_button]`

| Setting | Type / default | Effect |
| --- | --- | --- |
| `trigger` | optional string, unset | `disabled`, `hold_back` (legacy), or `back_start` (recommended). Unset preserves old configurations: nonzero `hold_ms` selects `hold_back`; zero disables mapping. |
| `hold_ms` | nonnegative integer, `0` | Hold the selected trigger this many milliseconds before emitting Guide. `0` disables synthetic mapping for every trigger. |
| `rumble_duration_ms` | nonnegative integer, `50` | Duration of the activation rumble pulse; `0` disables it. |
| `rumble_intensity` | number, `0.5` | Activation pulse strength from `0.0` to `1.0`. |
| `suppress_home` | boolean, `false` | Drop the client's physical Home/Guide button; remapped Home presses remain available. |

The global default remains disabled, so Select/Back can be held for any duration.
Physical Guide is already supported by Moonlight's controller button flags;
use it directly when available. `suppress_home` filters only physical Guide,
including when synthetic mapping is disabled, and never filters synthetic Guide.

With `back_start`, lone Back and Start presses pass through immediately. When a
packet first contains both, both are released/consumed and a one-shot hold timer
starts. Holding the complete chord through the threshold sends Guide and the
configured rumble pulse. Releasing either member releases Guide. Both members
remain consumed until both are released, including when cancelled before the
threshold; no synthetic Back/Start taps are replayed. Other buttons, including
DualSense Edge extended buttons, pass through unchanged. Each controller has
independent state, discarded on disconnect or session teardown.

This deliberately prioritizes immediate ordinary input: if Back or Start was
sent before its partner arrived, the game can see that earlier single-button
press. It cannot be retroactively erased. An intentional chord is consumed as
soon as both members are observed; it does not send the combination to gameplay.
Games using Back+Start themselves should use `disabled` or physical Guide.

**Migration:** existing configurations specifying only `hold_ms = 750` remain
legacy `hold_back`: Back is withheld, short release emits a 100 ms Back tap,
and a long hold emits Guide. To restore real Select holds while retaining a
shortcut, add `trigger = "back_start"` to that table. `trigger = "disabled"`
disables synthesis regardless of a retained nonzero threshold. Unknown trigger
names fail configuration parsing. Explicit policies are preserved on serialization.

Recommended example:

```toml
[stream.control.gamepad]
emulation = "auto"
xbox_fallback = "xbox"
sony_transport = "bluetooth"
playstation_fallback = "dualsense"
motion_profile = "dualsense"

[stream.control.gamepad.home_button]
trigger = "back_start"
hold_ms = 750
rumble_duration_ms = 50
rumble_intensity = 0.5
suppress_home = true
```

## `[compositor]`

[Source](../moonshine-core/src/session/compositor/config.rs).

| Setting | Type / default | Effect |
| --- | --- | --- |
| `gpu` | optional string, automatic selection | Select a DRM render node using an absolute path (such as `/dev/dri/renderD128`), render-node name, or case-insensitive substring of its device `uevent` information (such as a PCI identifier). `MOONSHINE_RENDER_NODE`, if set, overrides this. |
| `capture_mode` | string, `"auto"` | `auto` directly exports a fullscreen DMA-BUF only when it represents the complete visible scene; `composited` forces GLES scene composition for compatibility diagnosis. |
| `vrr_capture` | string, `"auto"` | `auto` uses presentation-driven capture in Game Mode when the client explicitly requests it, up to the stream's frame rate. A paired Qt V+ client in Foundation compatibility can also use it when the request field is absent. `off` uses the fixed refresh clock. Save and restart Pyroshine to apply this host setting. See [capture pacing](PIPELINE_OPTIMIZATION.md#capture-pacing-and-source-timing). |
| `detached_frame_rate` | integer, `0` | Frame callbacks per second while no client receives the stream (detached or reconnecting), which paces most games (FIFO presentation) to that rate to save power and GPU time while nobody watches. `0` keeps the stream's rate. A returning client gets the stream rate on the next refresh. Games that render without waiting for the compositor are unaffected, and games may treat the lower rate like a slow display. |
| `late_frame_callbacks` | boolean, `false` | Experimental. Let a game that waits for the display (V-Sync) and finishes its frames early start each one later, so the picture shows newer input. A game whose frames suddenly take longer can miss a frame; Pyroshine then goes back to the normal timing for a while. See [late frame callbacks](PIPELINE_OPTIMIZATION.md#late-frame-callbacks). |
| `hdr` | boolean, `true` | Allow HDR when both the GPU probe and client support it. Disabling it also stops advertising HDR support. |
| `dolby_vision` | boolean, `false` | Allow Dolby Vision 8.1 and 8.4 in Game Mode when HDR is enabled. Needs a client that asks for it and shows the video directly, and [`encoder = "nvenc"`](#streamvideo) on an NVIDIA graphics card that encodes 10-bit HEVC. Save and restart Pyroshine to apply this host setting. See [setting up Dolby Vision](NATIVE_PRESENTATION.md#dolby-vision-81). |
| `steam_mode` | boolean, `true` | Enable Steam window filtering and use the Steam-controlled focus strategy, similar to Gamescope's `-e`. |
| `keyboard` | table | XKB keyboard configuration below. |

See [compositor architecture](COMPOSITOR.md) for scene capture and Steam input behavior.

To allow Dolby Vision, set these fields in the existing tables of `config.toml`
and restart Pyroshine:

```toml
[compositor]
dolby_vision = true

[stream.video]
encoder = "nvenc"
```

GPU selection is verified against the opened capture node before codecs are
advertised and before a session becomes ready. Vulkan must expose the same DRM
render device, or the same complete PCI address when DRM identity properties are
unavailable. Names, vendor IDs and enumeration order are not identity proofs.
The opened capture device also selects the Vulkan adapter, so `compositor.gpu`
and `MOONSHINE_RENDER_NODE` apply to capture and encoding together. If that
adapter is unavailable to Vulkan, cannot be identified or lacks video/compute
support, setup fails with the requested identity. Check its Vulkan driver and
loader/ICD configuration. Cross-device encoding is currently unvalidated and
rejected; there is no implicit copy fallback. Automatic capture selection
retains the NVIDIA/AMD/other preference and stable node sorting.

### `[compositor.keyboard]`

| Setting | Type / default | Effect |
| --- | --- | --- |
| `layout` | string, `""` | XKB layout name, for example `us` or `de`. Empty uses the host's X11 keymap from systemd-localed (what `localectl` shows), read for each stream, and `us` when it cannot be read. `client` uses the layout of the client's keyboard, so that each key types what its label shows; the host's until the client tells it, and for clients that do not. Nightjar on Windows and Linux tells it. |
| `variant` | string, `""` | XKB layout variant; empty uses the layout default, or the host's when `layout` is empty. |
| `model` | string, `""` | XKB keyboard model; empty uses XKB's default, or the host's when `layout` is empty. |
| `options` | optional string, unset | XKB options such as `caps:escape`. Omit to use no explicit options, or the host's when `layout` is empty. |

With `layout = "client"`, `variant` is not used, and `model` and `options` keep their
meaning. When the client has the host's layout, the host's variant and further
layouts stay. Desktop Mode always uses the desktop's own layout.

## `[[application]]`

[Source](../moonshine-core/src/session/application/config.rs). Each entry needs a
`title` and a `command`; the other fields may be omitted.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `title` | string, required | Application name shown to clients. Also used to derive its ID, so keep titles distinct and stable. A discovered game with the same title (ignoring case) is replaced by this entry, which lets you override its command or box art. |
| `command` | array of strings, required for Game Mode | Executable followed by arguments. Use a nonempty array and an absolute executable path. |
| `working_directory` | optional path string, unset | Directory the application starts in, for a game that loads its data relative to where it runs. `~` and environment variables are expanded; the result must be an absolute path to an existing directory, or the launch fails. A [profile](TIPS.md#use-another-steam-account-in-the-stream) that lacks a folder of your home starts in its own home directory instead. `pre_command`, `prep_command` and `post_command` run there too. Unset starts in your home directory. |
| `boxart` | optional path string, unset | Local cover image (PNG, JPEG, WebP, BMP or ICO). Missing art is resolved from an icon named like the title when possible. |
| `output_scale` | optional number, effective `1.0` | Wayland output scale for this application. Finite values from `0.25` through `8.0` are accepted; other values fall back to `1.0`. The physical video resolution stays at the client's requested size. |
| `pre_command` | array of command arrays, `[]` | Run in order on the host, outside the sandbox, before the application starts, with its environment and working directory. A failed command, or one still running after 90 seconds, stops the launch. They can see and stop your desktop's processes (for example a desktop Steam). Every entry must name an executable found in `PATH` (or an absolute path); otherwise the launch fails and the log names the entry (for example `pre_command[1]`). |
| `post_command` | array of command arrays, `[]` | Run in order on the host after the application's sandbox stopped, also after a failed launch. Useful for cleanup. The session waits for them before accepting another application or completing shutdown. Each has up to 90 seconds, within a shared 180-second cleanup budget (including termination and reaping). A command that exits non-zero or times out is logged as a warning and the remaining commands still run; only a command that cannot be confirmed stopped ends cleanup and restarts Pyroshine. Resolved like `pre_command`; an unresolvable entry fails the launch rather than being skipped. |
| `prep_command` | array of `{ do = [...], undo = [...] }` tables, `[]` | Host preparation and paired rollback. Do runs after all pre commands, in order; Undo of completed Do operations runs in reverse order before the post commands. Either side may be omitted or empty. Both are validated before launch. The same per-command timeout applies, and Undo/post share the cleanup budget. |
| `stdout` | optional string, effective `"null"` | Where the output goes, with systemd's `StandardOutput` names: `journal` (read it with `journalctl -t '<title>'`), `inherit` (Pyroshine's log), `file:/path`, `append:/path` or `truncate:/path`. The host preparation and cleanup commands write there too. |
| `stderr` | optional string, effective `"null"` | Where the error output goes, with the same names. Set `journal` to capture errors; the sandbox's own errors go there too. |
| `launch_timeout_secs` | nonnegative integer, `2` | An exit within this many seconds of the launch counts as a failed launch, which the client sees. The wait for host preparation is separate; HTTP/browser launch has a total 60-second wait, including preparation. |
| `profile` | optional string, unset | The ID of the profile in which the application always runs: with a home folder of its own, `~/.local/share/moonshine/profiles/<ID>`, and a private `/tmp`, for example for [a second Steam account](TIPS.md#use-another-steam-account-in-the-stream). Letters, digits, `_`, `-` and `.`, not starting with `.`. The folder is created at the first launch. `console`, its name in the prereleases of 0.27, is still read; the web interface writes `profile` when you change the entry. Set only one of them. |
| `gamepad_emulation` | optional string | Overrides `emulation` in [the controller settings](#streamcontrolgamepad). Omit to inherit. Explicit `"auto"` uses client metadata even if the global setting forces a model. |
| `gamepad_sony_transport` | optional string | Overrides `sony_transport` for the application. Omit to inherit. |
| `gamepad_xbox_fallback`, `gamepad_playstation_fallback`, `gamepad_motion_profile` | optional strings | Override the Auto fallbacks for this application. Omitted values inherit independently. |
| `touchpad_mode`, `touchpad_options_switch`, `touchpad_scroll`, `touchpad_sensitivity`, `touchpad_tap`, `touchpad_press`, `touchpad_two_finger`, `touchpad_corner` | optional | Game Mode only. Same values as [the controller settings](#streamcontrolgamepad). Omitted fields inherit individually. Both manual applications and discovered application overrides support these fields. |
| `host_gamepads` | boolean, `false` | Also give the application the computer's own controllers. By default the sandbox shows it only the stream's gamepads. |
| `env` | table of strings, `{}` | Extra environment variables for the application, for example `env = { COSMIC_BACKEND = "winit" }`. They override the variables Pyroshine sets (such as `DISPLAY` and the frame limiter's). Names use letters, digits and `_` and do not start with a digit. Support bundles keep the names and redact the values. |
| `frame_limit_mode` | optional `"off"`, `"stream"` or `"custom"`; unset uses [`[frame_limit]`](#frame_limit) | Frame limiting for this application. `"off"` opts out of a global limit. |
| `frame_limit_fps` | optional integer `10`–`1000` | Frame rate for `"custom"`; unset uses `frame_limit.fps`. |
| `frame_limit_method` | optional `"proton"` or `"mangohud"` | Limiter for this application; unset uses `frame_limit.method`. |

Commands are argument arrays rather than shell scripts. For shell syntax,
variable expansion, pipes, or redirection, explicitly run a shell, for example
`["/usr/bin/bash", "-c", "your script"]`. Do not assume `~` or `$HOME` expands
in arbitrary argument strings or boxart paths (`working_directory` does expand them). Empty or unresolvable hook
commands fail launch, with the entry named in the log. TLS paths and scanner
source paths explicitly support shell-style path expansion.

Every Game Mode application runs in a sandbox; see [`[sandbox]`](#sandbox).
It gets the environment of your user's systemd manager (as a user service
would), then Pyroshine's variables, then `env`.

Host commands are run as argv arrays, without an implicit shell. Each command has a
private process group. On cancellation or timeout, Pyroshine kills that group and
waits for its leader to be reaped and the group to disappear; a group that does
not disappear prevents potentially overlapping cleanup. Commands must wait for
any helpers that modify application state, including on failure. Processes that
escape the group (for example through `setsid`, external services or privilege
changes) cannot be reliably owned; do not rely on Pyroshine to stop them.
Cleanup is not guaranteed after SIGKILL, a host crash or power loss. A
nonzero pre still aborts launch; post commands still run on failed launches
that reached preparation, unless stopping the application or pre is unconfirmed.

`prep_command` adds paired preparation without changing how pre and post commands behave.
The order is **pre → Do → application → Undo (reverse order) → post**. A failed
Do aborts launch; only earlier successful Do operations are undone. An empty Do
counts as completed once reached, so an Undo-only pair is valid. An empty Undo
is a no-op. A failed Do is responsible for rolling back its own partial changes.
Undo and post continue after a failed command within their shared 180-second
budget: a non-zero exit (for example `pkill` finding nothing) or a timeout is
logged as a warning and does not affect the next session. Commands left when
the budget runs out are skipped with an error in the log. Only a command whose
termination cannot be confirmed stops cleanup; that is a teardown failure, and
Pyroshine restarts so that no new launch overlaps it. Both
halves run as the service user, without an implicit shell or elevation option.
The existing check for Steam already running on the host still uses the
`pre_command` exception; keep a pre command if you use it to close desktop Steam.

For example, add this to an existing `[[application]]` (or use
`[[application_scanner.prep_command]]` under a scanner). Both forms use the
same argv vectors; the example script prints only supported variables:

```toml
[[application.prep_command]]
do = ["/home/user/pyroshine/examples/application-hooks/print-environment.sh", "start"]
undo = ["/home/user/pyroshine/examples/application-hooks/print-environment.sh", "stop"]
```

The Web UI's application and scanner editors expose **Preparation (Do / Undo)**
under advanced launch settings, including pair ordering. As with other launch
settings, saved changes require a service restart. Desktop Mode does not run
these commands.

Applications and their host pre/post and Do/Undo commands receive a snapshot of the original
launch. These are runtime environment variables, not TOML fields:

| Variable | Value |
| --- | --- |
| `MOONSHINE_APP_ID`, `MOONSHINE_APP_NAME` | Application ID and title. |
| `MOONSHINE_APP_KEY` | Catalog key, such as `lutris:game#123` or `manual:0`; empty for a local launch without a catalog. Manual keys are configuration indices, not persistent discovered identities. |
| `MOONSHINE_APP_SOURCE`, `MOONSHINE_APP_NATIVE_ID` | Catalog source (`manual` or a scanner type) and launcher-native ID (empty for manual entries). Both empty for local tools without a catalog. |
| `MOONSHINE_CLIENT_NAME` | Operator-assigned name of the authenticated paired client, or an empty string (including browser and local tool launches). Never a fingerprint or a caller-supplied ID. |
| `MOONSHINE_CLIENT_WIDTH`, `MOONSHINE_CLIENT_HEIGHT` | Requested width and height in pixels. |
| `MOONSHINE_CLIENT_FRAMERATE`, `MOONSHINE_CLIENT_FPS` | Requested refresh rate in Hz (equivalent). |
| `MOONSHINE_CLIENT_HDR` | `true` or `false`: the client's original HDR request, even if capture cannot support it. |
| `MOONSHINE_CLIENT_GCMAP` | Requested gamepad mask as a signed decimal 32-bit integer (`0` if absent). |
| `MOONSHINE_CLIENT_HOST_AUDIO`, `MOONSHINE_CLIENT_ENABLE_SOPS` | `true` or `false` (default): client requests for host audio and game-settings optimization, not capabilities or enabled functionality. |
| `MOONSHINE_CLIENT_AUDIO_CONFIGURATION` | `2.0`, `5.1`, `7.1` or `7.1.4`. |
| `MOONSHINE_CLIENT_AUDIO_SURROUND_PARAMS` | The client's `surroundParams` digits (such as `21101`), empty if absent or not in that form. |
| `MOONSHINE_CLIENT_AUDIO_CHANNELS`, `MOONSHINE_CLIENT_AUDIO_CHANNEL_MASK` | Requested channel count and channel mask, in decimal. |
| `MOONSHINE_CLIENT_VRR` | `true` or `false`: the client's original VRR request. |
| `MOONSHINE_SESSION_ID` | Random UUID identifying this application launch; not a credential. |

Sunshine-compatible aliases are `SUNSHINE_APP_ID`, `SUNSHINE_APP_NAME`,
`SUNSHINE_CLIENT_NAME`, `SUNSHINE_CLIENT_WIDTH`, `SUNSHINE_CLIENT_HEIGHT`,
`SUNSHINE_CLIENT_FPS`, `SUNSHINE_CLIENT_HDR`, `SUNSHINE_CLIENT_GCMAP`,
`SUNSHINE_CLIENT_HOST_AUDIO`, `SUNSHINE_CLIENT_ENABLE_SOPS`,
`SUNSHINE_CLIENT_AUDIO_CONFIGURATION` and `SUNSHINE_CLIENT_AUDIO_SURROUND_PARAMS`. They are generated
from the same values. As with other environment variables, the application's
`env` table takes precedence by exact name; overriding one spelling explicitly
can therefore make it differ from its aliases. A resume does not update the
application's environment or rerun its pre commands. `DXVK_HDR` remains a
separate capability-based setting; requested HDR is not negotiated HDR, including
for browser launches. Browser and local tool launches use the default gamepad,
host-audio, SOPS and surround-parameter values. Moonlight's optional numeric
metadata fields are read as 32-bit integers (unsigned for flags); nonzero flags
mean true. As with Sunshine, a value that cannot be read uses its default and
is logged; it never refuses the launch. `surroundParams` is kept only when it is
at most 16 ASCII digits, its documented form; a valid layout also chooses the
stream's Opus layout ([client integration](CLIENT_INTEGRATION.md#audio-quality)). Treat
client-supplied metadata as data in scripts, not as shell code.
See [tips](TIPS.md) for Gamescope and hooks and the
[environment example](../examples/application-hooks/README.md).

In Game Mode an application's sound goes only to the stream. PulseAudio clients
reach Pyroshine's audio server through `PULSE_SERVER`; `PIPEWIRE_REMOTE` keeps
native PipeWire clients away from the desktop's PipeWire, so libraries such as
SDL and OpenAL Soft use PulseAudio instead. An application that can output only
through PipeWire, JACK or ALSA's PipeWire plugin has no stream audio. To give
one application the desktop's PipeWire anyway (its sound then plays on the
host), set `env = { PIPEWIRE_REMOTE = "pipewire-0" }` for it.

```toml
[[application]]
title = "Plasma Desktop"
command = ["/usr/bin/startplasma-wayland"]
output_scale = 1.5
stdout = "journal"
stderr = "journal"
launch_timeout_secs = 10
```

Desktop sessions have [session and login-screen limitations](TIPS.md#run-a-desktop-environment-for-a-full-remote-desktop).

### Auto HDR for a Game Mode application

Auto HDR expands the picture of an SDR game to HDR when the device streams in HDR. It is on by default
for games that Pyroshine recognizes, such as Steam games. Games with their own HDR stay as they are.

To change it in the web interface:

1. For every application, open **Settings → Video → Picture** and set **Auto HDR**. It is there while
   **HDR** is on. The brightness and color values are advanced settings.
   For one application, choose **Edit** beside it under **Applications** instead.
2. Save and restart Pyroshine.
3. Start the game from a device with HDR turned on and a 10-bit HEVC, 10-bit AV1 or
   [PyroWave HDR](PYROWAVE.md#auto-hdr-in-game-mode) stream.
4. Check **Home → Video → Auto HDR**: it says **Active** and which conversion is used.

A single device can [block Auto HDR or use other values](MANAGEMENT.md#set-the-client-hdr-and-auto-hdr-of-a-device).

In `config.toml`, the values for every application are under `[compositor.auto_hdr]`:

```toml
[compositor.auto_hdr]
auto_hdr_mode = "auto"
auto_hdr_peak_nits = 750
```

The same fields work in an `[[application]]` and in the `[[application_override]]` of a discovered game.
What you leave out there follows `[compositor.auto_hdr]`.

| Setting | Range or choices | Default |
| --- | --- | --- |
| `auto_hdr_mode` | `"off"`, `"auto"`, `"explicit_sdr"` | `"auto"` |
| `auto_hdr_backend` | `"auto"`, `"vulkan_itm"`, `"true_hdr"` | `"auto"` |
| `auto_hdr_peak_nits` | 100–10000 nit | 1000 |
| `auto_hdr_sdr_white_nits` | 80–500 nit | 203 |
| `auto_hdr_middle_gray_nits` | 1–200 nit | 36 |
| `auto_hdr_intensity_percent` | 0–100% | 100 |
| `auto_hdr_contrast_percent` | 50–200% | 100 |
| `auto_hdr_saturation_percent` | 0–200% | 100 |

Middle gray must be below SDR white, and SDR white below the peak. If the values of a device break this
rule together with the others, Pyroshine uses the application's values and says so in the log.

**Mode.** `"auto"` expands only recognized games. `"explicit_sdr"` also expands an application that
Pyroshine does not recognize as a game, and is needed for a stream in HLG, where the peak is at most
1000 nits. `"off"` turns Auto HDR off. For an SDR application that is not recognized:

```toml
auto_hdr_mode = "explicit_sdr"
auto_hdr_peak_nits = 750
```

**Backend.** `"vulkan_itm"` is Pyroshine's own conversion and works on every supported graphics card.
`"true_hdr"` is [NVIDIA TrueHDR](NATIVE_PRESENTATION.md#optional-nvidia-truehdr), which needs an NVIDIA
RTX card and a runtime that you [download in the web interface](MANAGEMENT.md#download-nvidia-truehdr); a
stream fails if it cannot be used. `"auto"` uses TrueHDR if its runtime is installed, the streams' graphics
card is from NVIDIA and the values are in its range, and Pyroshine's own conversion otherwise. If TrueHDR
stops working during a stream, `"auto"` goes on with Pyroshine's own conversion.

## `[desktop]`

[Managed Desktop Mode](DESKTOP_MODE.md) takes over the existing KDE Plasma or
GNOME Wayland session for the Desktop Mode entry. Library games remain isolated.
It creates a client-sized SDR virtual display, disables physical outputs, and
restores display configuration after Stop or a disconnect grace period. Existing
applications stay open; window placement is best effort.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `enabled` | boolean, `false` | Offer one Desktop Mode entry to clients. |
| `title` | string, `"Desktop Mode"` | Name of the automatically offered entry. |
| `gpu` | optional string, unset | Match the desktop compositor's GPU (render node path, name or PCI address). Unset uses Wayland DMA-BUF feedback, or the only render node. Independent of `compositor.gpu` and `MOONSHINE_RENDER_NODE`. |
| `encoder` | `"auto"`, `"vulkan"`, `"vaapi"`, `"nvenc"`; default `"auto"` | Conventional encoder preference for Desktop Mode, probed on the actual capture GPU at each launch. Does not affect Game Mode. |
| `input` | boolean, `true` | Authorize remote keyboard/pointer through the host portal and EIS; false permits view-only. |
| `audio` | boolean, `true` | Route desktop playback to the client and restore destinations on exit; false keeps playback local. |
| `disconnect_grace_secs` | integer 0–86400, `30` | Retain takeover during reconnect; 0 restores immediately on disconnect. Explicit Stop always restores immediately. |

```toml
[desktop]
enabled = true
# gpu = "/dev/dri/renderD129"  # Set only when automatic detection is insufficient.
# encoder = "vaapi"            # Optional Desktop Mode encoder preference.
disconnect_grace_secs = 30
```

A manually configured `[[application]]` may use `mode = "desktop"` and
`command = []` to name the entry explicitly; only one Desktop Mode entry is
automatically added. `mode` defaults to `"game"`. Desktop Mode executes no
commands, hooks or sandbox, and its gamepads go to your desktop. `output_scale` applies to Game Mode;
managed Desktop Mode remembers the scale chosen by each paired client, starting
at 100% for a new client. On KDE, adjust the virtual display's scale in
**Display Configuration** while streaming; see [Desktop Mode](DESKTOP_MODE.md).

## `[[application_scanner]]`

[Source](../moonshine-core/src/app_scanner/mod.rs). Scanners run when Pyroshine
starts and again whenever their launcher's metadata changes, so installed,
removed and renamed games reach clients without a restart (see
[`[library]`](#library)). Adding, removing or editing a scanner still requires
a restart. Each entry requires `type`.

All scanner types accept `pre_command`, `post_command`, `prep_command`, `stdout`, `stderr`,
`launch_timeout_secs`, `env`, `profile` and the `frame_limit_*` overrides, with the same
defaults and behavior as applications.
Those values are copied to each discovered application. Scanners do not accept
`output_scale`, `title`, `boxart` or `working_directory` overrides directly; use
[`[[application_override]]`](#application_override) for individual discovered games.

| `type` | Source setting | Launch setting | Discovery |
| --- | --- | --- | --- |
| `steam` | `library`: required path string | `command`: required array; `{game_id}` is replaced in each argument | Installed Steam games and non-Steam shortcuts added to the host's Steam Library. |
| `lutris` | `pga_db`: path string, defaults to the user's data directory + `/lutris/pga.db` (usually `~/.local/share/lutris/pga.db`) | `command`: required array; `{slug}` is replaced | Installed entries from the Lutris database. |
| `heroic` | `config_dir`: path string, defaults to native Heroic config when present, otherwise an existing Flatpak Heroic config, otherwise the native path | `command`: required array; `{app_name}` and `{runner}` are replaced | Installed games across Heroic stores and sideloaded apps; excludes DLC. Native config is usually `~/.config/heroic`; Flatpak config is `~/.var/app/com.heroicgameslauncher.hgl/config/heroic`. |
| `epic` | `data_dir`: path string, defaults to the user's data directory + `/com.epicgames.eglv2` (usually `~/.local/share/com.epicgames.eglv2`). `cache_dir`: optional path string, defaults to `~/.cache/com.epicgames.eglv2` | `command`: required array; `{app_id}` (the URL-encoded `namespace:item:app` of the launcher's deep link), `{namespace}`, `{item_id}`, `{artifact_id}`, `{app_name}`, `{install_dir}` and `{name}` are replaced | Games installed by the Linux Epic Games Launcher (EGL v2), from its `installations.jsonl`, with titles and release names from its catalog caches. Games start through the launcher's deep link, so it keeps handling sign-in, updates and cloud saves. Unfinished installs, add-ons and Fab content are left out; a game installed twice is listed once, from its newest install. If the catalog has no release name for a game yet, its deep link uses the artifact ID, which may not start it, and a warning is logged; the next scan after the launcher refreshes its catalog fixes the link. |
| `bottles` | `data_dir`: path string, defaults to the first of `~/.local/share/bottles` and `~/.var/app/com.usebottles.bottles/data/bottles` that holds a `library.yml` | `command`: required array; `{bottle}`, `{program_id}` and `{name}` are replaced. `umu_command`: optional array for UMU entries; `{umu_game}` and `{name}` are replaced | Programs added to the Bottles Library ("Add to Library"), not every program Bottles finds. UMU entries appear once Bottles reports them ready, and only with `umu_command`; entries Bottles starts through Steam are left to the Steam scanner. |
| `faugus` | `data_dir`: path string, defaults to the first of `~/.local/share/faugus-launcher` and `~/.var/app/io.github.Faugus.faugus-launcher/data/faugus-launcher` that holds a `games.json`, then the same under `~/.config` and the Flatpak `config` directory, where older Faugus releases kept it | `command`: required array; `{game_id}` is replaced. `include_hidden`: boolean, `false` | Games in the [Faugus Launcher](https://github.com/Faugus/faugus-launcher) library. Each starts in the folder holding its executable (its `working_directory`), as from Faugus' own window; `faugus-launcher --game` alone keeps the caller's directory, and some games quit at once elsewhere. Hidden games are skipped unless `include_hidden = true`; games using Faugus' Steam runner are left to the Steam scanner. |
| `desktop` | `directories`: required array of path strings | No `command` field; uses the desktop entry's `Exec` | Recursively scan `.desktop` files in the supplied directories. |

Scanner source paths support `~` and environment-variable expansion. Placeholder
substitution applies to scanner `command` arguments, not pre/post or Do/Undo hooks.
Scanner launchers must be installed separately.

The Steam scanner also reads `userdata/*/config/shortcuts.vdf` in the configured
Steam installation. Add a non-Steam game to Steam on the host, then refresh the
client's app list after Steam saves the shortcut. If it has not appeared, exit
Steam normally to save it and use **Rescan** in Pyroshine's web interface.
Shortcuts launch through Steam, preserving their launch options, working
directory and Steam Play/Proton settings. They must be available to the Steam
account used for streaming. `{game_id}` is the full 64-bit launch ID for these
entries; keep it intact in `steam://rungameid/{game_id}` commands. Native and
Flatpak installations use the same scanner behavior.

Box art comes from local files only, best first: for Steam, art you set in
Steam (`userdata/*/config/grid`), then the portrait, capsule and header art
Steam caches in `appcache/librarycache`, then the icon of a Steam desktop
shortcut; for Lutris, cover art, banners and its shortcut icon; for Heroic, the
cover art it cached; for the Epic Games Launcher, the box art its own window
has shown (it caches nothing else); for Bottles, the grid art it downloaded, then the
program's icon; for Faugus, the game's cover, then its banner and icon; for desktop entries, the entry's icon. If an image cannot
be read or decoded, the next one is used; clients show a placeholder when none
works. Nothing is downloaded.

Each discovered game keeps its client-facing ID across rescans, renames,
reinstalls and restarts (see [Applications](MANAGEMENT.md#applications)). The
catalog leaves out what clients do not need twice: a desktop shortcut that
starts a Steam, Lutris, Heroic, Epic, Bottles or Faugus game already in the catalog, the same game
found by two scanners of one launcher, Steam's Proton and runtime tools, and
DLC. Games with equal titles from different launchers get the launcher in their
title, for example `Hades (Steam)` and `Hades (Heroic)`. Individual games can be
hidden from clients in the web interface's **Applications** page.

The desktop scanner also accepts:

| Setting | Type / default | Effect |
| --- | --- | --- |
| `include_terminal` | boolean, `false` | Include entries marked `Terminal=true`. |
| `resolve_icons` | boolean, `true` | Resolve desktop entry icons into local boxart paths. |

Desktop entries are identified by their desktop file ID, as in the XDG menu
specification: an entry in a directory listed earlier overrides the entry with
the same ID in a later directory, and hides it when marked `Hidden=true` or
`NoDisplay=true`. List user directories before system ones.

Examples (add only the scanners you want; this list replaces the default scanner):

```toml
[[application_scanner]]
type = "steam"
library = "$HOME/.local/share/Steam"
command = ["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]

[[application_scanner]]
type = "lutris"
command = ["/usr/bin/lutris", "lutris:rungame/{slug}"]
stdout = "journal"
stderr = "journal"

[[application_scanner]]
type = "heroic"
command = ["/usr/bin/heroic", "heroic://launch?appName={app_name}&runner={runner}"]

[[application_scanner]]
type = "epic"
command = ["epic-games-launcher", "com.epicgames.launcher://apps/{app_id}?action=launch&silent=true"]

[[application_scanner]]
type = "bottles"
command = ["bottles-cli", "run", "-b", "{bottle}", "--program-id", "{program_id}"]
umu_command = ["bottles-cli", "umu", "run", "--game", "{umu_game}"]

[[application_scanner]]
type = "faugus"
command = ["faugus-launcher", "--game", "{game_id}"]

[[application_scanner]]
type = "desktop"
directories = ["$HOME/.local/share/applications", "/usr/share/applications"]
include_terminal = false
resolve_icons = true
```

With `profile`, the scanner reads the launcher's data in that profile's home
folder: a path in your home folder (with `~`, `$HOME` or written out) means the
same path there, and the applications it finds start in that profile. Start
the launcher once in the same profile (an `[[application]]` with that
`profile`) and install games there; a new profile's home is empty. The default paths
come from your own home folder, so set the path if the profile uses another
installation of the launcher (for example the Flatpak).

```toml
[[application_scanner]]
type = "steam"
library = "~/.local/share/Steam"
command = ["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]
profile = "alex"
```

For Flatpak Steam, see the [D-Bus wrapper recipe](TIPS.md#run-flatpak-steam-inside-pyroshines-compositor);
Flatpak Bottles and Flatpak Faugus Launcher use [the same wrapper](TIPS.md#run-flatpak-bottles-or-faugus-launcher-inside-pyroshines-compositor).
A bare `bottles-cli` only works for a natively installed Bottles. Bottles starts
programs that live outside the bottle (for example on a separate game drive)
through `wine start`, which exits at once, so the session ends shortly after
launch; games installed inside the bottle are unaffected.

## `[[application_override]]`

[Source](../moonshine-core/src/app_scanner/overrides.rs). Customize a single
application found by any scanner without replacing it with a manual entry.
`key` is the exact catalog key shown in **Applications**, for example
`lutris:petit-planet`, `steam:620`, or `desktop:example.desktop`. Keys must be
unique. Unknown keys from a supported scanner are retained so games can be
uninstalled and reinstalled without losing their settings. A shortcut alias
is not an alternate override key: use the canonical catalog entry.

Every setting of `[[application]]` can be overridden. An omitted setting
inherits the discovered value (including the scanner's defaults). Set a
scalar explicitly even when it is `false`, `0` or `"off"`; `command` replaces
the entire argv, with literal arguments (scanner placeholders have already
been expanded during discovery). `mode = "desktop"` retains Desktop Mode's
existing behavior: no application or host hooks are launched.

`clear` is a list of optional fields to remove from the discovered configuration:
`working_directory`, `boxart`, `output_scale`, `stdout`, `stderr`, `profile`,
`frame_limit_mode`, `frame_limit_fps`, `frame_limit_method`. For example clearing
`profile` uses the ordinary home for launch, without changing where the scanner
looks for games; clearing a frame limit setting uses the global frame limit.
Clearing `boxart` removes all art candidates; setting `boxart` uses only the
specified path. A field cannot be set and cleared together.

Each of `pre_command`, `post_command` and `prep_command` has a corresponding
`*_mode` setting:

| Mode | Behavior |
| --- | --- |
| `inherit` (default) | Keep the scanner's list. A nonempty local list is invalid in this mode. |
| `append` | Scanner pre/Do commands precede application pre/Do commands. Application post commands precede scanner post commands; Undo runs in reverse order of completed Do commands. |
| `replace` | Only the application's list is used. Omit the list or set it to `[]` to disable the inherited hooks. |

The `env` table merges by name, with application values winning. `env_remove`
removes names from the inherited application configuration's `env` table;
it does not unset variables from the host or generated launch environment.
Setting and removing the same variable is invalid. All hooks and the application
receive the resulting launch environment, not a new environment on resume.

```toml
[[application_override]]
key = "lutris:petit-planet"
pre_command_mode = "append"
pre_command = [["/home/user/scripts/print-environment.sh", "start"]]
post_command_mode = "replace" # disables inherited post commands
prep_command_mode = "append"
host_gamepads = false
launch_timeout_secs = 0
clear = ["profile"]
env_remove = ["OLD_OPTION"]
env = { EXAMPLE = "enabled" }

[[application_override.prep_command]]
do = ["/home/user/scripts/print-environment.sh", "start"]
undo = ["/home/user/scripts/print-environment.sh", "stop"]
```

Changes apply after restarting Pyroshine. Title, command and profile overrides
do not change catalog identity, visibility, scanner discovery or the retained
scan cache. Shadowing by a manual entry and duplicate shortcut reconciliation
are decided using the original discovery metadata. Resetting an override means
removing its table; it does not remove or hide the game. The **Applications**
page can edit overrides and reset them, including those for missing games.

## `[library]`

[Source](../moonshine-core/src/app_scanner/service.rs). Controls how the
application list follows launcher changes while Pyroshine runs. Discovery never
interrupts a stream: a game that is removed or hidden while it runs keeps
running, and clients see the change in their app list.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `auto_refresh` | boolean, `true` | Watch each scanner's launcher metadata (Steam manifests, library folders and non-Steam shortcuts, the Lutris database, Heroic library files, the Epic Games Launcher's installations log, catalog caches and image cache, the Bottles Library, the Faugus library and its art, desktop-entry directories) and rescan a launcher a few seconds after it changes. When `false`, the list changes only at startup and with **Rescan** in the web interface. |
| `poll_interval_secs` | integer, `300`; `30`–`86400` | Seconds between checks for changes that file notifications cannot report, such as network file systems, a drive that is mounted later or an exhausted inotify watch limit. A check compares file metadata only; a launcher is rescanned only when it changed. |

A launcher location that cannot be read (an unmounted drive holding a Steam
library, a file the launcher is rewriting) keeps its games offered from the last
successful scan, for up to seven days, and is retried; the **Applications** page
shows the error and what to do about it.

```toml
[library]
auto_refresh = true
poll_interval_secs = 300
```

## `[frame_limit]`

[Source](../moonshine-core/src/session/frame_limit.rs). Asks launched games to
render no more frames than the stream can send. It is off by default and changes
nothing when off. Pyroshine already paces games that wait for the display
(vsync); a game with vsync off renders as fast as the GPU allows and the
surplus frames are dropped at capture, using GPU time the encoder competes for.
Capture timing and VRR capture are unchanged either way.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `mode` | `"off"`, `"stream"` or `"custom"`; `"off"` | `"stream"` limits to the frame rate of the stream that launches the application; `"custom"` to `fps`. |
| `fps` | integer `10`–`1000`, `60` | Frame rate for `"custom"`. |
| `method` | `"proton"` or `"mangohud"`; `"proton"` | `"proton"` sets `DXVK_FRAME_RATE` and `VKD3D_FRAME_RATE`, the limiters built into Proton/Wine's Direct3D translation: Direct3D 8–12 games. Native Linux games are not limited. `"mangohud"` sets `MANGOHUD=1` and `MANGOHUD_CONFIG=no_display,fps_limit=N`: every Vulkan game, including Proton's, with MangoHud's overlay hidden. It needs MangoHud installed (and its 32-bit layer for 32-bit games); when its Vulkan layer is missing, launches use `"proton"` instead. OpenGL games are not limited by either. |

Applications and scanners override these with `frame_limit_mode`,
`frame_limit_fps` and `frame_limit_method`.

```toml
[frame_limit]
mode = "stream"
method = "proton"

[[application]]
title = "Desktop"
command = ["/usr/bin/startplasma-wayland"]
frame_limit_mode = "off"
```

- The limit applies only to the application Pyroshine launches and its
  children (including games started by a Steam client Pyroshine launched). It
  is set in that application's environment: your desktop Steam, Steam's own
  settings and games you start locally are never affected, and no helper
  process runs.
- It is fixed when the application starts. A reconnect at another frame rate
  keeps the running game's limit; restart the game to change it.
- Your own settings win: a `DXVK_FRAME_RATE`, `VKD3D_FRAME_RATE` or MangoHud
  configuration (`MANGOHUD_CONFIG`, `MANGOHUD_CONFIGFILE`, `DISABLE_MANGOHUD`,
  `MANGOHUD_DLSYM`)
  in the service or inherited user manager environment is kept, and a game's own launch options
  (Steam's `… %command%`, `env` in the command) apply after Pyroshine's.
- With `"mangohud"`, MangoHud's own configuration file is not read for these
  games, so its overlay stays hidden even with `mangohud %command%`. Use
  `"proton"` for games where you want your MangoHud setup.
- Gamescope inside a game's launch options has its own limiter (`-r`); set
  `frame_limit_mode = "off"` for such games, or the two limits may disagree.
- Settings change at the next launch of a game; `pyroshine healthcheck` and the
  web interface's **Logs → Diagnostics** report what the configured limiter covers on this host.

## `[sandbox]`

[Source](../moonshine-core/src/sandbox/mod.rs). Every Game Mode application
runs in a [bubblewrap](https://github.com/containers/bubblewrap) sandbox
(from upstream Moonshine). It is not a security boundary: the application still
sees your files (outside a profile) and other host resources. Its runtime and session bus are private. The sandbox:

- shows the application only the stream's gamepads (and with `host_gamepads`
  your own controllers): its `/dev/input` starts empty, and the session's pads
  are added while it runs. The package's udev rule keeps the stream's pads from
  your desktop, so desktop games do not take them;
- does not show the raw (`hidraw`) devices of the PC's keyboards and mice, through which a program
  could read every key that is typed at the PC. The other raw devices stay, such as a keyboard's
  lighting. If a program needs one of the hidden ones, name it under `devices`;
- shows the application only its own stream's X, Wayland and sound sockets, not those of your desktop
  or of another Pyroshine;
- keeps a [profile](#profiles) from the services of the PC: in place of the PC's system bus it has an
  empty one of its own, so applications that need NetworkManager, UPower, BlueZ or logind do not get
  them there, and Steam shows its "no network" icon although it is online. Use the PC's own session
  for those. A `profile` from before 0.27 keeps them;
- runs the application in its own PID namespace, so stopping the session stops
  every process it started, also ones that went to the background;
- gives it a systemd user manager and session bus of its own, so programs that
  run `systemctl --user` (such as `start-cosmic`) work in the stream. This needs
  the packaged service, whose cgroup is delegated. Without delegation, it
  attempts a standalone private `dbus-daemon`; it never uses the host session bus;
- takes configuration variables from the service environment and, when available,
  the user manager, but not the host desktop's session identity or activation
  endpoints. Service values and application overrides take precedence. Configure
  essential custom PATH, Wine, Proton, Vulkan and locale settings in the service
  or application so they are available before login too;
- lets applications create input devices, such as Steam Input's controllers,
  through a uinput proxy (the `cuse` module and the package's udev rule), which
  a sandbox can have open up to 128 times at once. On a
  kernel without CUSE, such as Unraid's, applications get the real `/dev/uinput`
  instead. Steam Input's controllers then work too, but other sessions and your
  desktop can also see what applications create there. With the proxy, keyboards
  and mice created that way also reach the game in Game Mode, so
  remappers such as AntiMicroX work without extra setup. A device made through the proxy never
  has a power, sleep, suspend or restart key, a lid or dock switch, or the SysRq key, so an
  application cannot suspend or restart the PC with one. Print Screen, which is the SysRq key,
  still reaches the game in Game Mode. One way is left: on a PC whose screen shows a text
  console (nobody signed in to a desktop there), Ctrl+Alt+Del from such a keyboard restarts the
  PC, as from a real one. `sudo systemctl mask ctrl-alt-del.target` turns that off;
- puts Pyroshine's `steamos-session-select` first in `PATH` for Steam, so
  **Switch to Desktop** in Steam's power menu ends the session. Steam runs it
  only with `-steamos3`, which the default Steam commands use.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `devices` | array of paths, `[]` | More device nodes or folders to show in the sandbox's `/dev`, for example `/dev/ttyACM0`. The GPU, `/dev/fuse`, `/dev/ntsync` and sound devices are always there. |
| `hide` | array of paths, `[]` | Files and folders that applications must not see, for example `~/.config/moonshine` (Pyroshine's private key) and `~/.local/share/moonshine/state.toml` (the paired clients). In the sandbox a folder is empty and a file cannot be opened. `~` and `$VARIABLES` are expanded and symbolic links resolved when an application launches; paths that do not exist then are skipped. With a `profile`, paths in your home folder are already out of sight, except in the [`extra_folders`](#profiles) of profiles, where they are hidden too. An extra folder in a hidden one is not shown. |
| `stop_timeout_secs` | integer seconds `0`–`30`, `5` | How long applications get to exit when a stream stops: every process in the sandbox gets SIGTERM, and SIGKILL after this time. Raise it for a game that saves when it exits. Clients wait for the application to exit before they start the next stream. |

```toml
[sandbox]
hide = ["~/.config/moonshine", "~/.local/share/moonshine/state.toml"]
stop_timeout_secs = 20
```

Entries of the host's `/dev` that Pyroshine itself cannot look up, for example
under a mandatory access control policy in a container, are left out of the
sandbox instead of stopping it from starting.

bubblewrap must be installed and able to nest a sandbox (Steam's games run in
one). The health check fails without it. On Ubuntu, unprivileged user
namespaces need the package's AppArmor profile; see
[the tip](TIPS.md#ubuntu-allow-the-application-sandbox).

## `[profiles]`

[Source](../moonshine-core/src/profiles/config.rs). A profile is a home folder of its own
on this PC, for example for one person with their own Steam. Profiles themselves are not in
this file: Pyroshine keeps them in its state (see [profiles](PROFILES.md)). These
settings are what all of them share. They change nothing while there are no profiles.

| Setting | Type / default | Effect |
| --- | --- | --- |
| `shared_libraries` | `"auto"` or array of paths, `"auto"` | The Steam library folders whose games profiles can play without installing them again. `"auto"`: every library of the Steam of the account that runs Pyroshine, and its custom Proton versions. Pyroshine only reads them. `[]` shares no games. Each folder is one that Steam lists under **Settings → Storage**, with a `steamapps` folder in it. |
| `extra_folders` | array of strings, `[]` | More folders that a profile with the short folder list sees. `"/path"` can only be read; `"/path:rw"` can be written too. The files of the profiles themselves, `layers_dir` and Pyroshine's data folder, stay hidden in them, and one that is such a folder or in it is not shown at all, with a line in the log. If the same disk is mounted a second time, or has snapshots, below one of these folders, the files are still seen there. |
| `layers_dir` | path string, `""` | Where profiles keep what they change in shared libraries outside your home folder, in `<layers_dir>/<ID>/`. Give it a folder of its own: profiles that see only their own files see nothing else in it but the shared libraries. Empty: `~/.local/share/moonshine/profile-layers`. The folder must be on a Linux file system such as ext4, XFS or btrfs. It must not be in `~/.local/share/moonshine/profiles`, where the profiles' home folders are: Pyroshine refuses that setting. Pyroshine does not move what is in the former folder. |

`~` and `$VARIABLES` are expanded in all of them. A path that is then not absolute, or that
contains `..`, is refused.

```toml
[profiles]
shared_libraries = ["~/.local/share/Steam", "/mnt/games/SteamLibrary"]
extra_folders = ["/srv/music", "/srv/mods:rw"]
layers_dir = "/mnt/games/profiles"
```

## Diagnostics outside config.toml

With the service stopped, use `pyroshine /absolute/path/config.toml healthcheck`
to inspect the same configuration as the service. The config path is positional;
there is no `--config` option. This check binds ports, so it reports conflicts
if the server is running. See [healthcheck troubleshooting](TIPS.md#healthcheck-fails).

Logging is controlled by `MOONSHINE_LOG` (the security audit log, `pyroshine::audit`, is written unless the
value names `pyroshine`), and an explicit PyroWave library can be selected with
`MOONSHINE_PYROWAVE_LIBRARY`. For service environment changes, use a systemd
`[Service]` override with `Environment=...` and restart. Detailed library and
GPU validation guidance lives in [PYROWAVE.md](PYROWAVE.md); build and installation
instructions live in [BUILDING.md](BUILDING.md).
