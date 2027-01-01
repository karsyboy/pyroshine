# Client integration

Pyroshine extends the GameStream API only with additive, versioned elements
that standard Moonlight clients ignore. This guide is the contract for the
clients built on them, chiefly [Nightjar](https://github.com/RamazanKara/nightjar).

Clients use the existing GameStream trust: there is no separate credential,
port or service. Launching, resuming and quitting stay the standard
`/launch`, `/resume` and `/cancel` requests of a paired client, handled by the
session manager like any other client.

## Launch errors

A launch that cannot start returns a GameStream error whose message the
client shows; clients display it rather than parsing
the code. Codes relevant to Steam launches (`SessionFailure::code`, also in the
management interface's problem log):

| Code | Cause |
| --- | --- |
| `steam_already_running` | A Steam client of the service's user is already running outside the session and would take the launch over. The launch is refused before the command runs; Pyroshine never closes that Steam. Entries with `pre_command` hooks are not checked. |
| `session_busy` | Another session is starting or stopping. |
| `launch_timeout` | The application did not reach an active state in time. |

## Refused by permissions

The host operator can restrict a paired client
([client permissions](SECURITY_ADMINISTRATION.md#client-permissions)). The
refusals have status 403 and a message to show:

| Message | Request |
| --- | --- |
| `This device may not start applications on this PC` | `/launch` |
| `Another device is using this PC` | `/cancel`, `/resume` or a replacing `/launch`, while another client owns the session |

A refusal changes nothing and does not consume the request's `rikey`.
`/serverinfo` tells a paired client its permissions as Apollo's bits (`Permission`).
An unpaired one gets none: Nightjar takes the field as support for typing a
one-time PIN, and Pyroshine has only [pairing links](#pairing).

## Packed full chroma in Game Mode

Nightjar can reconstruct full-resolution chroma from a 4:2:0 HEVC or AV1
hardware decoder. Pyroshine offers version 1 for the NVENC modes that
pass the encoder and compute-conversion probes. The table uses the same
carrier codec and bit depth as an ordinary stream.

| Mode bit | Carrier | Source colors |
| --- | --- | --- |
| 1 | HEVC Main (8 bit) | SDR |
| 2 | HEVC Main10 | SDR or HDR10 |
| 4 | AV1 Main (8 bit) | SDR |
| 8 | AV1 Main (10 bit) | SDR or HDR10 |

1. Read `Packed444Modes` from `/serverinfo` to see which modes the host can
   offer in Game Mode. Zero means no packed carrier passed the probes, or that
   a Desktop Mode session runs.
2. Check `a=x-rl-video.packed444Version:1` and
   `a=x-rl-video.packed444Modes:<mask>` in DESCRIBE for the selected session.
3. In ANNOUNCE, request an offered carrier with ordinary 4:2:0 sampling and
   `a=x-rl-video[0].chromaPacking:1`. The viewport is the displayed size.
   The coded picture rounds width up to 64 and height up to 8, then doubles
   the padded height. At 1920×1080 this gives a 1920×2160 carrier.

The source uses the requested sample range and the usual SDR or PQ transfer.
Packed HEVC or AV1 PQ uses the carrier's 10-bit 4:2:0 profile for
[Auto HDR eligibility](NATIVE_PRESENTATION.md#auto-hdr-eligibility).
For HDR10+ on packed HEVC Main10 PQ, check
`a=x-rl-video.packed444Hdr10Plus:1` in DESCRIBE and send
`a=x-rl-video[0].packed444Hdr10Plus:1` with the packed ANNOUNCE.
The offer requires NVENC carrier and luminance-conversion probes in Game Mode.
The decoder can read the HEVC T.35 prefix SEI and use it to tone map the
unpacked picture. Packed PQ uses static HDR10 if the client omits the opt-in
or the selected carrier does not support packed HDR10+.

A packed request outside the probed modes or coded size limits receives
RTSP 400 with a packed-chroma reason phrase so Nightjar can retry with a
conventional carrier. Changing packing or HDR10+ at resume creates a new
encoder epoch that starts with an IDR.

## Confirmed frames

After a loss the encoder predicts from the newest frame before it. A loss longer than
the reference window (100 to 150 ms at 60 FPS) leaves none, and only a key frame helped.

`LtrAckVersion` 1 in `/serverinfo` offers a way out. For a client that launches or
resumes with `rlLtrAck=1`, the encoder now and then marks a frame (bit 0 of byte 25 in
each packet). The client confirms it with control message `0x0350` and the frame number
once it is decoded. The newest confirmed frame stays outside the window, for up to 240
frames (AV1: 120), and an invalidation can go back to it.

Only the Vulkan Video encoder keeps such frames. It takes two more places in the picture
buffer; where a large frame leaves none, the stream goes on without. VA-API, NVENC and
PyroWave never mark a frame.

## Error correction chosen by the client

`FecControlVersion` 1 in `/serverinfo` offers it. `rlFecPercentage` on `/launch` or
`/resume` picks the parity of an H.264, HEVC or AV1 stream:

| Value | Effect |
| --- | --- |
| `host`, or absent | `[stream.video]` decides |
| `auto` | Automatic, between 10% and 50%, starting at `fec_percentage`; inside the bitrate |
| `0` to `255` | Fixed, at most 50%, on top of the video bitrate and within the client's total |
| Anything else | The request is refused |

The client's choice also replaces `fec_mode = "off"`. PyroWave keeps the PC's settings.

With `auto`, control message `0x5539` sets the level. About once a second it counts the
packets of the finished blocks and those that never arrived. Protection rises at once to
three times the lost share plus two points, holds for 10 seconds and falls no further than
the latest report asks. Loss that parity repaired does not raise it any further. A block
that was lost still raises it at once, as described in
[FEC policy](PYROWAVE.md#fec-policy). Nightjar sends the reports to every host that lists the
message; without `auto` they change nothing.

## Session cipher

`<SessionCiphers>` in `/serverinfo` and `a=x-rl-cipher` in DESCRIBE are a mask of the ciphers the host
takes: 1 AES-128-GCM, 2 ChaCha20-Poly1305, 4 authenticated audio. A client picks a cipher with `x-rl-cipher.choice` in ANNOUNCE. With 0,
1 or without the attribute the stream uses AES-128-GCM, as for every other client.

ChaCha20-Poly1305 is faster on devices whose processor has no AES instructions, and slower everywhere else.
Nightjar asks for it by itself on such devices. It applies to the control stream, and to video where the
[encryption policy](CONFIGURATION.md#stream) has it encrypted: the choice never turns encryption on or off.
Packets keep their layout and nonces. The key is HKDF-SHA256 of the launch key, with `rikeyid` (32 bits,
big-endian) as the salt and `rubylight chacha20-poly1305 v1` as the info.

A value that is not offered gets status 400. The choice is made once for a launch or resume: a second ANNOUNCE
with another one gets 400, too.

### Authenticated audio

With `x-rl-audio.aead:1` in ANNOUNCE, audio packets (when audio is encrypted) and microphone packets are sealed
with the cipher of the stream instead of Moonlight's AES-128-CBC, which does not notice a changed packet.
Released Nightjar (since 7.4) asks for it by itself from every host that offers it.

| | Audio | Microphone |
| --- | --- | --- |
| Header, authenticated | The RTP header; its SSRC (big-endian) is the round | The 12 bytes of the plain format with flags 1, then the round (little-endian) |
| After it | The encrypted payload and a 16-byte tag | The same |
| Key: HKDF-Expand-SHA256 of the launch key, filled up with zeros to 32 bytes | Info `rl-audio-aead-v1` and `rikeyid` | Info `rl-mic-aead-v1` and `rikeyid` |

The nonce is `rikeyid` and the packet's 64-bit counter: the sequence number, and above it the round, which grows
each time the sequence number starts again. `rikeyid` and the counter are big-endian. The host takes each audio
round from the launch key's own counter (`session/keys.rs`), so no nonce comes twice when a client reconnects
with the same key: a stream may begin at any round. The parity packets protect the sealed packets, and name the
round of their block as the SSRC in their FEC header.

A microphone packet counts only if its counter is above every one before it under that key, so a copy or a
late packet is dropped. A client that reconnects with the same key has to go on counting, or use a new key.

## Network test

`GET /pyrowave-udp-probe` over paired HTTPS lets a client test the way to it with UDP packets, as
Vibeshine and Rubylight do. `PyroWaveUdpProbeVersion`, `PyroWaveUdpHandshakeVersion`,
`PyroWaveUdpProbeBurstVersion` and `PyroWaveWireBudgetVersion` (all 1) in a paired client's
`/serverinfo` offer it. Nightjar needs all four. The last one means elsewhere that PyroWave's
bitrate includes headers and parity; here `PyroWaveCriticalFecPercentage` comes on top.

| Parameter | Meaning |
| --- | --- |
| `kbps` | 5000 to 3000000, the rate on the wire |
| `packetsize` | 256 to 8192; each packet has 48 bytes more |
| `token` | 32 hexadecimal digits |
| `handshake` | Must be `1` |
| `fps`, `pacekbps` | Optional: frames per second (10 to 500, else 60), and the rate within a frame (at least `kbps`) |

1. The answer's headers come at once. `X-PyroWave-Udp-Port` is the port for the token: the video
   port, or another one if that is taken.
2. The client sends its token there within 1.5 seconds. It counts only from the address of the HTTPS
   connection. The packets go to the port it came from, which must not be below 1024. Without a
   token nothing is sent.
3. The packets come for two seconds, through the video stream's own sender: the token, the packet's
   number (32 bits, big-endian) and filler. Unlike the stream's, a frame that starts late does not
   go faster than `pacekbps` to catch up: the client judges that rate.
4. The body then says how many packets there should be, how many were sent and how long it took.

There is one test at a time. While a session exists the status is 400, by which Nightjar knows that
nothing was tested. A second test gets 429, and so does the 401st within an hour. The test ends when
the client closes the connection, and when any session starts: the launch waits until its port is free.

Nightjar's **PyroWave pace calibration** sends what it found as `x-ss-video[0].pyrowavePaceMbps` in
ANNOUNCE; see [PyroWave pacing](PYROWAVE.md#transport-pacing-and-diagnostics).
It keeps one pace for each network, whatever the bitrate was. A pace above what the slowest
link carries depends on that link's buffer, which larger frames overflow. Pyroshine then
[slows down by itself](PYROWAVE.md#a-slower-hop-on-the-way), after a few damaged pictures at the
start of each stream; calibrating again after raising the bitrate avoids these.

## Jumbo packets

When the route to a paired client has an MTU above 1500, `MaxVideoPacket` in `/serverinfo` and
`a=x-rl-max-packet-size` in DESCRIBE offer the largest video packet, at most 8192 bytes. The route's
MTU already accounts for a VLAN or VPN. `[stream.video].max_packet_size` lowers or withdraws the offer.
Nightjar asks for jumbo packets only with its **Jumbo frames** setting on, on a local network, and
after a network test with that size passed.

They save a few percent of bandwidth, and no CPU time worth mentioning on the host. Their use is
PyroWave at very high bitrates: a frame has at most four blocks of 255 packets, so with usual packets
error correction no longer fits a stream above about 560 Mb/s at 60 FPS. With jumbo packets it does.

- **A size that the route cannot carry is lowered** at ANNOUNCE, for every client. Video packets are
  never fragmented, so such a stream would stay black.
- **Frames smaller than 16 jumbo packets use normal packets.** Parity is made of whole packets, so few
  large ones would cost more and protect less.
- **The stream goes on with normal packets** (1296 bytes) when the client moves to another network,
  when this PC's network refuses the size, or when they do not reach the client for three seconds in a row.
  The last rule finds a switch that drops large packets without a word: the client then asks for lost
  frames, or its reports (`0x5539`) count few of the packets that were sent. Only a new connection gets
  jumbo packets again.

## HDR display brightness

In Game Mode, a client can say how bright its HDR display is. Applications then
[draw for that display](NATIVE_PRESENTATION.md#the-clients-display).

- **At launch and resume** (`HdrCalibrationVersion` 1 in `/serverinfo`): `rlHdrPeakNits`, and
  optionally `rlHdrMaxFallNits` and `rlHdrMinMillinits` (thousandths of a nit). Each is a whole
  number up to 10000. Without a full-frame level it is two fifths of the peak, without a black
  level 0.05 nits. One unusable value drops all three; the request goes on without them.
- **During a stream** (control message `0x5531` in DESCRIBE): the display the picture is on now.
  Nightjar sends it at the start and when the window moves to another display. A report without a
  peak, of a display that shows no HDR, or with values no display has, changes nothing.

Peaks are taken as 200 to 4000 nits, full-frame levels as 100 to 2000, at most the peak, and black
levels as at most 0.5 nits. Each launch and resume starts anew: nothing is kept from the client
before, nor from the same client's last stream.

## Another size or frame rate during a stream

In Game Mode, DESCRIBE lists control message `0x5532`. With it a client asks for another
size and frame rate without reconnecting: Nightjar's **Stream size** editor and automatic
quality. Rates are rounded to whole frames per second.

- **Requests settle first.** The newest one is carried out once no other came for 200 ms,
  and at most once a second.
- **The encoder switches between two frames.** The first frame of the new size is a key
  frame. Frame numbers, RTP time, the bitrate and everything else that was negotiated go on.
- **The game's output follows**, as a monitor that changes its mode. Until it has, or if the
  game keeps its size, the picture is scaled.
- **There is no reply.** Without an encoder for the new mode the stream keeps the old one and
  sends a key frame.
- **PyroWave and Desktop Mode** keep their mode.

A reconnect negotiates its mode again and starts from there.

## Night mode and headphone surround

The native API offers both to every paired client (`audio.night_mode`,
`audio.headphone_surround`). `GET audio` reads them and `POST audio/settings` switches them
for the client's own stream. `/launch` and `/resume` take `audioNightMode` and
`audioHeadphoneSurround`, each `on` or `off`.

A stream starts with what its launch names, else with what the client last switched for the
same application since the server started, else with `[stream.audio]`. A change applies from
the next packet and is never saved.

Headphone surround needs the application's sound in 7.1. A stereo stream that starts with it
captures 7.1; one that switches it on later gets it from its next stream (`next_stream`), and
an application that is already running may stay in stereo until it restarts. Switched off
again, 7.1 is mixed down as usual. A client that asked for surround places it itself
(`client_surround`).

## A client whose address changes

DESCRIBE offers `a=x-rl-roaming:1`. A client that changed networks then keeps its stream
without a resume: on the control port it proves its new address with its launch key, in four
52-byte datagrams that Nightjar's `client-roaming.md` specifies. Pyroshine follows that
document, with these choices of its own:

- Clients that do not ask are bound to their address, as before. Only a client that announced
  `ML_FF_SESSION_ID_V1` may move to another IP address.
- A stream that is not encrypted does not move from the LAN to where the
  [encryption policy](CONFIGURATION.md#stream) wants encryption. The request gets no answer,
  and the client reconnects after its own patience.
- After a move, PyroWave frames no longer burst at the speed of the old wired link.
- Roaming does not extend `[stream].timeout`.

## Settings the operator makes for one client

The operator can limit a paired client's bitrate, adapt it to the network, limit the frame rate
of the games it starts, choose how it starts to listen, and give it a Steam account of its own
([manage clients](MANAGEMENT.md#manage-clients)). A client needs nothing for this: `/serverinfo` and
DESCRIBE already answer with its own values. What it asks for in a launch or resume request comes
first, except above its highest bitrate, which also bounds `GET /bitrate`.

That account is in a [profile](PROFILES.md), which applies when the client launches Steam or a
Steam game. The reply to a `/resume` of one that runs in another profile than it would for this
client carries
`<clientWarning>steam_account_kept</clientWarning>` and `<clientWarningMessage>`, which Nightjar
shows once the stream runs. A `/resume` of a session in a profile whose
[shared games](PROFILES.md#when-a-shared-game-changes-while-a-profile-is-on) changed on the PC in
the meantime carries the code `shared_game_changed` with their names. No other reply has these
elements.

The operator assigns a client to one or more profiles. This uses only the application list,
so it works with every client:

- `/applist` and the native library differ from client to client. They have the games of all its
  profiles, each once. A game has the same ID in every profile, so a client's saved settings stay valid.
- `/launch` and `/appasset` know only the entries of the client's own list. `currentgame` can be
  an application that is not in it, when another client started it. For a client that has neither the
  profile of a session nor the Main profile, `/resume` and `/cancel` answer with the status 400, as `/launch` answers
  an unknown application. If the profile has a PIN, `/resume` answers a client with the Main profile like that too,
  unless it started the session; `/cancel` ends it. The same goes for Desktop Mode, which the operator can take from single clients.
- `/launch` of something that several of its profiles have answers as always, and the stream then begins with
  [the selection of a profile](PROFILES.md#the-selection-in-the-stream). A client needs nothing for that but to send its
  input. `currentgame` is the launched application meanwhile, and the stream ends like any other
  if the player leaves. `/resume` by another client is refused with the status 403.
- See [what a client is offered](PROFILES.md#what-a-client-is-offered).

## Sound on the PC too

A client that launches or resumes with `localAudioPlayMode=1` (Nightjar's **Keep PC audio
playing**) also hears the session on the PC in Game Mode. What applications play goes to the
default output of the desktop user's sound server, PipeWire or PulseAudio, where the volume
mixer lists it as **Streamed game**. Night mode and headphone surround apply to the client's
sound only. It plays while the client streams, at most 150 ms behind, and needs a logged-in
user; without a sound server the log says why and the stream goes on. Desktop Mode has its own
[audio settings](DESKTOP_MODE.md).

## Adapting the bitrate to the network

With `[stream.video].adaptive_bitrate`, off by default, the host lowers the video bitrate
while the network cannot carry it. DESCRIBE then lists two control messages. Nightjar
stops lowering the bitrate itself as soon as `0x5538` is listed, so neither is listed while
the setting is off.

| Message | Direction | Meaning |
| --- | --- | --- |
| `0x5547` | client to host | About every 50 ms: when each video packet arrived, or that it did not |
| `0x5538` | client to host | Whether the client wants notices |
| `0x5538` | host to client | The negotiated and the current bitrate, and whether the network limits it |

The host compares the arrivals with the times it sent the packets:

- **A queue that grows** or **more than 10% loss** lowers the bitrate to 85% of what arrived,
  at most every 0.3 seconds.
- **Less than 2% loss without a queue** raises it: 8% per second, more slowly near the rate at
  which a queue last grew, and never above the negotiated bitrate.
- **Loss between the two** and short outages change nothing. Error correction handles those.

The lowest bitrate is 1 Mb/s, or 20 Mb/s with PyroWave. Changes need no key frame. A client
that sets a bitrate with [`/bitrate`](#live-bitrate) takes over for the rest of its stream. A
reconnect starts again at its negotiated bitrate.

When the PC's own network interface is the bottleneck, sending waits instead of a queue
growing, and the frame rate falls rather than the bitrate.

## Foundation ABR and bandwidth probe

Moonlight Enhanced and Moonlight Qt V+ can opt into host bitrate adaptation over
the GameStream HTTPS listener with their paired TLS certificate. The ABR offer
applies to the caller's active H.264, HEVC or AV1 Game Mode stream. The paired
Standard compatibility profile keeps this offer off. An ABR write also requires
an attached control peer for that authorization generation.

| Method and path | Contract |
| --- | --- |
| `GET /api/abr/capabilities` | `supported`, `version` 1 and `hostMaxBitrate` in kbit/s. |
| `POST /api/abr` | `enabled`, optional `minBitrate` and `maxBitrate` in kbit/s, optional `mode` set to `balanced`. Zero selects the default. Success reports `initialBitrate`, the effective range and `bitrateApplied`. |
| `POST /api/abr/feedback` | `packetLoss` as a percentage (0–100), `rttMs` in milliseconds (0 when unavailable), `decodeFps`, `droppedFrames` and `currentBitrate` in kbit/s. Reports `reason`, `bitrateApplied` and, when needed, the encoder's applied `newBitrate` in kbit/s. |
| `GET /api/network/capabilities` | Version 1 with the `bandwidth-probe-v1` download limits and cooldown. |
| `GET /api/network/probe?bytes=4194304&nonce=...` | Exact requested length when complete. Returns `X-Bandwidth-Probe-Version` and echoes the nonce in `X-Bandwidth-Probe-Nonce`. |

Foundation ABR caps the rate at the negotiated video budget, which already
honors the paired device's limit. The automatic floor is 1 Mbit/s, or the ceiling
when it is lower. The host reduces the bitrate on high loss or a rise in
RTT and increases it in small steps after a clean interval. Decode FPS
and drop counts are diagnostic because the two clients count drops differently.
Sample spacing, the currently acknowledged bitrate and the pending encoder
command bound how fast feedback can change the rate. Both clients' version 1
requests omit a sequence number and a sender timestamp. A late report received
after reconnect at the same rate can be indistinguishable from a fresh report
once that certificate has opted into the new stream.

An accepted ABR configuration takes ownership from packet-arrival adaptation.
Disabling it holds the current rate. A manual HTTPS or Foundation control rate
request takes priority for the rest of the authorization. Resume starts at the
newly negotiated rate and requires fresh ABR configuration. A request still
reading its body across that boundary cannot change the new stream.

The download runs while the server is idle. It accepts 64 KiB to 4 MiB, at most
one transfer at a time, with a five-second global cooldown and a three-second
limit. It shares admission with the PyroWave calibration probes. Starting a
session ends the download, and a busy host returns 409. A competing probe or
cooldown returns 429 with `retryAfterMs`. The client measures TCP throughput
from the received bytes. This API leaves the UDP pace and MTU calibration
results untouched.

## Clipboard

Game Mode shares the clipboard of its applications with a client that has the
permission. `session/compositor/clipboard.rs` holds it for X11 and Wayland
applications alike; copies are read only when a client takes them.

| Way | For |
| --- | --- |
| Control message `0x5508`, both ways, listed in DESCRIBE | Copies up to 64 KB, as they happen. An empty text from the client asks for the applications' copies. |
| `GET` and `POST /actions/clipboard?type=text` or `type=png` | Copies up to 1 MiB of text or 16 MiB of PNG, on request (`webserver/clipboard.rs`) |

- Both need the permission, checked for each copy, and the client's own running stream.
- A frame that comes back with a token the host sent is dropped, so copies do not bounce.
- An application copy that offers both is sent as text.
- The content never appears in the log.
- Desktop Mode lists nothing: the desktop would have to give its consent for the
  clipboard, and may ask for it again on a PC where nobody can answer.

## PC commands

`/serverinfo` lists the names of the configured `[[stream.control.command]]` entries as
`<ServerCommand>`, in order, to a paired client that may run them. During its stream the
client sends control message `0x3000` with the place of one, as one byte or as a
little-endian u32 (`session/stream/control/pc_commands.rs`). At most one runs per second,
and there is no answer. The permission is checked again for each message.

## Resuming when nothing runs

`/resume` answers status 503, `No running app to resume`, when no session runs
or the running one is ending, as Sunshine does. The client can launch the
application instead: the launch waits for the previous session to finish
stopping. The refused `/resume` does not consume its `rikey`, so the launch may
send the same one. Other refusals keep their own status; 400
`Failed to update session keys` means that a session exists but cannot be
resumed, for example because it is still starting.

## Display modes

`/launch` and `/resume` take `mode=WIDTHxHEIGHTxREFRESH`. Besides whole
hertz, Pyroshine accepts the two fractional forms that Apollo-derived hosts
define and their clients send:

| Form | Example | Sent by |
| --- | --- | --- |
| Whole hertz, below 1000 | `1920x1080x60` | Every Moonlight client |
| Decimal hertz, up to three decimals | `1920x1080x59.94` | Nightjar, Vibepollo clients |
| Millihertz, 1000 and above | `1920x1080x59940` | Artemis, on a fractional-rate display |

The refresh is rounded to whole hertz (59.94 Hz runs at 60 Hz, as it does for
a client that sends `60`). Like Apollo, a value of 1000 or more is millihertz.

## Game Mode client diagnostics

Set `MOONSHINE_LOG=moonshine=info,moonshine_core::session::client_observation=debug`
when starting the server to see the negotiation summary. Its process-local
authorization generation changes whenever HTTPS launch or resume creates a grant.
A recent paired HTTPS serverinfo contributes once, within 60 seconds, for the
same verified certificate and peer address. Public discovery has no generation
association. DESCRIBE records the host codec mask used to build the reply.
ANNOUNCE records the client's explicit offer and the format accepted by the
session manager, if any. An absent field, an explicit zero and invalid input
appear separately.

Family hints come from an allowlist of leading User-Agent products and the
exact `clientname=VoidLink` value. Generic agents and names give an unknown
family. Conflicting brand hints are shown as `Conflicting`, which leaves the
family unresolved. Pairing status and requested capabilities appear separately
from the hint. The summary contains only classified evidence and protocol
fields from an allowlist, including numeric display limits in nits and the
field name when a luminance report is unusable.
The summary carries no raw headers, names, query strings, peer addresses, certificates,
keys or SDP bodies. Identical RTSP retries reuse the current summary.

Paired devices can set their family and compatibility mode in
[Clients](MANAGEMENT.md#manage-clients). Each native Game Mode launch or
resume snapshots the preferences of the verified certificate. A manual
family takes precedence over HTTP hints. With Automatic, missing or conflicting
hints leave the family unresolved. Later RTSP hints continue to appear in
diagnostics and the snapshot stays fixed for that authorization.

Automatic compatibility selects Foundation Sunshine for an explicitly selected
Moonlight macOS Enhanced, Moonlight V+ for PC or VoidLink family. Standard
compatibility uses ordinary format negotiation. Automatic and Foundation
Sunshine accept explicit Game Mode dynamic HDR offers. The macOS Enhanced profile
with Foundation Sunshine can also enable the
[limited Game Mode announcement](#experimental-macos-live-controls).

Selecting Nightjar uses its control HDR mode for an eligible record-framed
PyroWave stream. The client still negotiates the codec, framing and HDR
format with the host. Static HLG uses the stream's negotiated signal.

### Experimental macOS live controls

On the paired device, set **Family** to **Moonlight macOS Enhanced** and
leave **Compatibility** on **Automatic** or choose **Foundation Sunshine**
before launch or resume. An encrypted
Game Mode control peer can use the live commands after `StartB`.

| Opcode | Body (little-endian 32-bit words) |
| --- | --- |
| `0x5506` | `0, width, height` requests even dimensions from 256 to 8192, subject to encoder and stream limits. |
| `0x5506` | `1, fps` requests a finite IEEE 754 float from 10 to 500. The host rounds to whole frames per second. |
| `0x5506` | `2, kbps` requests 1–800,000 kbit/s, subject to the paired device's limit and encoder rate control. |
| `0x5507` | `width, height` confirms the applied output size to the requesting peer. |

The manager coalesces size and frame-rate changes. For a conventional stream,
it prepares the replacement encoder, updates the compositor output and input
mapping, and queues the reliable resolution confirmation before releasing the
new encoder to send an IDR. An unsupported mode keeps the previous encoder
configuration. If the output cannot take the new mode, it keeps the old one and
the encoder scales its pictures to the confirmed size. Other subtypes, including
retired subtype 9, are ignored. Bitrate requests use the existing encoder path
shared with [live bitrate](#live-bitrate).

The paired HTTPS `/serverinfo` advertises `FsCapabilityVersion=1` for this
profile when the offered catalog contains exactly one Game Mode entry named
`Desktop` or `桌面`, and all offered entries use Game Mode. Use an isolated
launcher or desktop application for that entry. Enhanced uses it for the
**Connect** button. The paired app list marks that entry with `FsKind=desktop`.
When the catalog offers one actual Desktop Mode entry, it receives the role
instead, keeping its configured title and application ID. Competing Game Mode
entries with Desktop-like names stay in the app grid. When multiple Desktop
Mode entries are offered, pick the intended entry in the app list.

Enhanced decides whether to use its live controls from `/serverinfo` before
selecting an application. Pyroshine omits the marker for a mixed catalog
and while a Desktop Mode session is active. Both HTTPS discovery and the
app list use `Cache-Control: no-store` for the opted-in device.

After PLAY, the paired owner of a conventional Game Mode stream can read the
isolated output's scale and choices with `GET /display-scale-options`.
An attached control peer can apply a JSON `scale_percent` with
`POST /display-scale`. Omit the target or
use the virtual output ID or name returned by the host. Output scale changes
the logical geometry and input mapping while preserving the stream pixel
dimensions, frame rate and encoder. A game that needs a larger logical output
can temporarily lower the effective scale. A resume restores the application's
configured scale. Enhanced's `/displays` query reports an empty list of
selectable monitors.

## Foundation audio in Game Mode

In Moonlight Enhanced, select PCM, AC-3 or E-AC-3 and choose stereo or 5.1.
In Game Mode, any paired client can select Foundation audio with an explicit
`x-ml-audio.codec` in ANNOUNCE when its compatibility profile permits
extensions. The **Standard** profile disables Foundation audio. Opus also
supports 7.1 and 7.1.4.

| Codec | Audio in each packet | Payload |
| --- | --- | --- |
| Foundation PCM | 5 ms, 240 samples per channel | Interleaved 48 kHz signed 16-bit little-endian. Stereo is 960 bytes and 5.1 is 2,880 bytes. |
| AC-3 | 32 ms, 1,536 samples per channel | One 48 kHz syncframe, up to 640 kbit/s. |
| E-AC-3 | 32 ms, 1,536 samples per channel | One 48 kHz syncframe, up to 384 kbit/s. |

All three use RTP payload type 97, a millisecond RTP clock, the negotiated
audio encryption and two FEC repair packets per four data packets. A resume
creates a fresh encoder and RTP/FEC block for its negotiated codec and layout.
Datagrams can exceed the path MTU and need IP fragmentation and reassembly.
Nightjar's negotiated PCM sizes and clocks are described under
[Lossless sound](#lossless-sound).

AC-3 and E-AC-3 require the host's FFmpeg encoders. Ubuntu 24.04 release builds
can load `libavcodec.so.60` and `libavutil.so.58` from the distribution.
For a host with a different FFmpeg major version, use a
[local build](BUILDING.md#dependencies) against its development headers.
Dolby codec bitrate requests are rounded down to a supported fixed frame size
within the applicable range, starting at 96 kbit/s for stereo and 192 kbit/s
for 5.1. The dashboard reports the effective bitrate.

ANNOUNCE returns RTSP 415 for unavailable codecs or layouts. Enhanced builds
with the AC-3 and E-AC-3 rejection dialog can choose Opus on their next attempt.
If Enhanced cannot retry automatically, select **Opus** before reconnecting.

## Dynamic range and bit depth

`/launch` and `/resume` take `hdrMode`; RTSP ANNOUNCE takes
`x-nv-video[0].dynamicRangeMode`. ANNOUNCE decides the stream:

| `dynamicRangeMode` | Request's `hdrMode` | Stream |
| --- | --- | --- |
| `0` or absent | any | 8-bit SDR |
| `1` | nonzero or absent | HDR10 (10-bit, BT.2020/PQ) |
| `1` | `0` | 10-bit SDR (sRGB, BT.709 primaries), H.264/HEVC/AV1 only |
| `2` | nonzero or absent | BT.2020 HLG, Game Mode with verified 10-bit HEVC or AV1 HLG in 4:2:0 or 4:4:4 |
| `2` | `0` | Refused with `hlg_unsupported` |

Rubylight clients can request static HLG with
`a=x-rl-video[0].hdrFormat:2` and `dynamicRangeMode:1`. Game Mode advertises
HLG in `HdrFormats` and `a=x-rl-video.hdrFormats` after the profile probe.
Bit 2 is set when every advertised 10-bit HEVC and AV1 profile passed its HLG
probe, or when the host has none and PyroWave has HLG. Bit 128 permits an
explicit record PyroWave HLG request. Foundation PYRF
selects HLG through its own capability flags and `dynamicRangeMode:2`.
See [PyroWave Auto HDR](PYROWAVE.md#auto-hdr-in-game-mode).

Moonlight clients send `hdrMode=1` with HDR and nothing otherwise. Sunshine
reads `dynamicRangeMode=1` as 10-bit encoding and HDR as a separate launch
choice, and Nightjar asks for 10-bit SDR that way: `hdrMode=0` outright, then
`dynamicRangeMode=1` with HEVC or AV1 Main10. The request is the one that
authorized the stream. Native Game Mode uses that request's explicit value
and records whether it was missing. A resume without the flag retains the
launch hint for the same verified certificate. A different client uses its own
offer. PyroWave's `dynamicRangeMode=1` stays HDR10. A codec the GPU cannot
encode in the negotiated format is refused. Repeating `hdrMode` makes the HTTP
request invalid, and repeating a numeric profile attribute makes ANNOUNCE invalid.

Bit 0 of `x-nv-video[0].encoderCscMode` selects full YCbCr sample range
when set and limited range when clear. Omission uses limited range.
Malformed or repeated values receive 400. The sample range is independent
of transfer, bit depth and chroma.

macOS Enhanced sends `hdrMode=1` for HLG, while Qt clients can send
`hdrMode=2`. Both select HLG with SDP mode 2. HTTP alone is a launch hint
for the compositor. An unsupported HLG request gets RTSP 415 with
`hlg_unsupported` during ANNOUNCE. HEVC VUI carries transfer 18
(ARIB STD-B67), BT.2020 primaries and the BT.2020 non-constant-luminance
matrix. Control message `0x010e` enables HDR with a zeroed static metadata
block. A change between PQ and HLG opens a new video epoch.
See [HLG output](NATIVE_PRESENTATION.md#hlg-output).

### Dynamic HDR offers in Game Mode

Clients may send the following session-level SDP attributes once per ANNOUNCE:

| Attribute | Values |
| --- | --- |
| `x-ss-video[0].dynamicHdrCaps` | Unsigned decimal mask. Bits 0 through 4 offer HDR10+, HDR Vivid PQ, HDR Vivid HLG, Dolby Vision 8.1 and Dolby Vision 8.4 respectively. Higher bits are ignored. |
| `x-ss-video[0].dynamicHdrPreference` | `0` automatic, `1` Dolby Vision, `2` HDR10+, `3` base only. |
| `x-ss-video[0].dolbyVisionDirectSurface` | `0` unavailable or `1` available. |

Missing capabilities offer no dynamic format. An explicit zero remains visible
in the diagnostic summary. Duplicate or malformed extension fields result in
400. The ordinary video profile is validated before selecting a metadata
format. An HDR10+ preference on HLG selects the HLG base with
`colorspace_unsupported`.

A successful ANNOUNCE with any of these fields includes `X-SS-Dynamic-HDR`.

| Value | Selection |
| --- | --- |
| `0` | Ordinary base, including a base-only preference or a profile selected on another backend. |
| `1` | HDR10+ on 10-bit HEVC PQ with 4:2:0 or 4:4:4 probed through NVENC, or AV1 Main10 4:2:0 PQ when the selected Game Mode encoder passed its probe. |
| `2`, `3` | Reserved for HDR Vivid on HEVC PQ and HLG respectively. Pyroshine does not select or emit either profile. |
| `4` | Dolby Vision 8.1 on limited-range HEVC Main10 4:2:0 PQ, with NVENC, the [host Dolby Vision setting](CONFIGURATION.md#compositor), a matching offer and Direct Surface. |
| `5` | Dolby Vision 8.4 on limited-range HEVC Main10 4:2:0 HLG, with NVENC probed for HLG, the same host setting, capability mask `16` and Direct Surface. |

Pyroshine keeps the probed encoder choice. A Dolby Vision offer can fall
back to HDR10+ when the client offered it, or to the ordinary base.
Dolby Vision offers follow this fallback while the host setting is off.
When applicable, `X-SS-Dynamic-HDR-Fallback` explains the choice using
`codec_unsupported`, `colorspace_unsupported`, `client_caps_missing`,
`direct_surface_missing`, `encoder_unsupported` or `preference`.
The base uses the negotiated transfer, bit depth, chroma and sample range.
With automatic selection, an offer containing only the matching Vivid
capability keeps the PQ or HLG base and reports `encoder_unsupported`.
Pyroshine selects at most one dynamic metadata format per negotiation.
Static mastering and content light metadata can accompany that format on PQ.
Without a verified AV1 Main10 encoder the host omits that profile from
`ServerCodecModeSupport`, and an explicit AV1 Main10 request receives RTSP
415. A client can negotiate a verified HEVC profile on the same host.
A client offering both Dolby Vision profiles gives priority to 8.1. An
HLG request should offer 8.4 alone among the Dolby Vision profiles.
The Game Mode negotiation summary includes the accepted choice and reason.
See [profile 8.1](NATIVE_PRESENTATION.md#dolby-vision-81) and
[profile 8.4](NATIVE_PRESENTATION.md#dolby-vision-84) for frame
eligibility and transitions.

The host omits both headers when the client sends none of the attributes or
the device uses Standard compatibility.
An identical body replays the last accepted extension choice on the same
authorization and peer address, including after PLAY. The CSeq follows the
retry. A fresh launch or resume negotiates from that client's offer.

## HDR display luminance

Native Game Mode clients can send `minBrightness`, `maxBrightness` and
`maxAverageBrightness` in cd/m² (nits) on launch or resume. Send all three
once. Values must be finite, with minimum in 0–100, peak in 1–10000, and
maximum average in 1–10000. Minimum ≤ maximum average ≤ peak.
An incomplete, repeated or invalid report is ignored as a unit.

The [Wayland output description](NATIVE_PRESENTATION.md#color-ownership) uses
the saved manual profile first, then the current [Rubylight display
report](#hdr-display-brightness), then the launch or resume triplet. Without a display
report or manual limits, the PQ target range is 0–10000 nits and the average
target is unspecified. The Clients page and debug summary show the Game Mode
profile's resolved source for the authorization.

## Color range and SDR matrix

RTSP ANNOUNCE takes `x-nv-video[0].encoderCscMode`, as Sunshine does: bit 0 is
the sample range, the bits above it the colorspace of SDR pictures.

| `encoderCscMode` | Range | SDR matrix |
| --- | --- | --- |
| absent | limited | BT.709 |
| `0` | limited | BT.601 |
| `1` | full | BT.601 |
| `2` | limited | BT.709 |
| `3` | full | BT.709 |
| `4` and above | by bit 0 | BT.709, with a warning in the log (Rec.2020 for SDR is not encoded) |

Moonlight on Apple TV asks for Rec.601 and shows the colors of a BT.709 stream
wrong; Nightjar asks for Rec.709 on every current device. H.264, HEVC and AV1
follow the request with Vulkan Video, VA-API and NVENC alike.

Only the matrix follows the request (Kr 0.299, Kb 0.114 instead of Kr 0.2126,
Kb 0.0722). The samples stay sRGB with BT.709 primaries, and the stream says
exactly that: H.273 primaries 1, transfer 13 and matrix 6 (1 for BT.709), with
the range flag. Sunshine and upstream Moonshine say primaries and transfer 6
(SMPTE 170M) as well, though they do not convert them either.

In an HDR stream the request applies to the SDR pictures (a desktop, or a game
that is not in HDR): they are encoded with the requested matrix and the stream
says so while they last. HDR pictures are always BT.2020 with PQ.

PyroWave has no code for BT.601 in its sequence header, and its clients convert
with BT.709: a PyroWave stream takes the range from bit 0 and ignores the
colorspace. The browser stream is BT.709 too.

The web interface's dashboard shows the matrix of a running stream in its
**Color** line, and the log names it in `Selected video mode` (`matrix`, and
`sdr_matrix` for the SDR pictures of an HDR stream).

## Audio quality

The stream layout and the bitrate are negotiated separately, independent of the
video codec. The client chooses the layout: channel count, and for surround the
GameStream high-quality layout (`x-nv-audio.surround.AudioQuality`), whose
separate mono streams it must decode. The bitrate of stereo and the normal
surround layouts is the host's `[stream.audio] quality`. Opus packets carry
their own size, so every client decodes every level. The high-quality surround
layouts keep their fixed bitrates. User-facing levels and bitrates are in
[`[stream.audio]`](CONFIGURATION.md#streamaudio).

A client that needs its own Opus multistream layout sends Sunshine's
`surroundParams` on `/launch` or `/resume`: one ASCII digit each for the
channel count, the stream count, the coupled stream count and the mapping
(`642014523` is 5.1 in 4 streams, 2 coupled, mapping `[0, 1, 4, 5, 2, 3]`).
DESCRIBE then advertises that layout for both qualities of its channel count,
and ANNOUNCE encodes with it; the bitrate stays the selected one. It holds per
connection: a resuming client that sends none gets the standard layouts. A
value that is not a valid layout (counts Opus cannot use, a mapping that
leaves a coded channel out) is logged and ignored.

### 7.1.4 surround

`<AudioLayouts>15` in `/serverinfo`, and `a=x-rl-audio.layout714` and
`a=x-rl-audio.layout714Hq` in DESCRIBE, say that a client may ask for 12 channels:
those of 7.1, then top front left and right, and top rear left and right. DESCRIBE
also lists both layouts as `surround-params`, after those of the other layouts and
with commas (`12,8,4,0,1,2,3,4,5,6,7,8,9,10,11`), because the usual form has one digit
for each number. Clients without 7.1.4 look for their own channel count and skip
these lines. The high-quality layout uses 176 kbit/s a channel, the most that fits
Moonlight's audio packets.

An application that plays fewer channels leaves the other speakers silent. One that
opened 7.1.4 keeps playing after a client with fewer speakers took over: its height
channels are then mixed into the speakers below them on the same side.

### Lossless sound

The low two bits of `<AudioCodecs>` in `/serverinfo` and
`a=x-rl-audio.codecs` in DESCRIBE offer PCM beside Opus. Select it with
`x-rl-audio.codec:2` in ANNOUNCE for interleaved 48 kHz signed 16-bit
little-endian audio in Moonlight's channel order, with the FEC and encryption
of Opus packets. Two framings exist:

| ANNOUNCE | Stereo | 5.1 | 7.1 | 7.1.4 | RTP timestamp counts |
| --- | --- | --- | --- | --- | --- |
| `x-rl-audio.codec:2` | 5 ms | 2 ms | 1 ms | 1 ms | milliseconds |
| and `x-rl-audio.pcmFormat:48000,16` | 300 samples | 100 | 75 | 50 | samples of a channel |

`48000,16` is the only format that `a=x-rl-audio.pcmFormats` offers. ANNOUNCE
returns 400 for an unsupported PCM format. 16-bit sound reaches the client
bit for bit while one application plays at full volume without night mode.

With parity and packet headers, stereo takes about 2.4 Mbit/s, 7.1 about
9.6 Mbit/s and 7.1.4 about 14.2 Mbit/s. The video encoder gives up as much, but at most a fifth of the client's
bitrate, as for Opus.

### Rubylight Dolby audio

In Game Mode, Nightjar and other Rubylight clients can request AC-3 or E-AC-3
in stereo or 5.1. The host sets each encoder's bit in `<AudioCodecs>` when its
FFmpeg encoder is available. The DESCRIBE offer for the session determines
which bits the client can select.

| Codec | Bit and ANNOUNCE value for `x-rl-audio.codec` | Stereo | 5.1 |
| --- | --- | --- | --- |
| AC-3 | 4 | 192 kbit/s | 640 kbit/s |
| E-AC-3 | 8 | 256 kbit/s | 768 kbit/s |

Each 32 ms syncframe goes out on RTP payload type 97 in chunks of 1,024 bytes.
A four-byte Rubylight header carries the version, first/last flags and a
wrapping 16-bit frame index. The final chunk is padded to the same size.
Chunks of a frame share a millisecond RTP timestamp. Every packet advances
the RTP sequence, and each set of four packets has two FEC repair packets.
Audio uses CBC when encrypted. The sender repeats a chunk with the next
frame during loss if the client requested repeats and the bitrate allows it.
A resume starts a fresh frame index, RTP clock and FEC block.

The FFmpeg requirements are shared with [Foundation audio](#foundation-audio-in-game-mode).
The inspected Nightjar Android app can select Dolby on outputs that report
direct support. The shared Nightjar desktop and Apple frontend selects PCM
when audio passthrough is enabled. The inspected Qt V+, Moonlight iOS,
VoidLink and tvOS-Buildable apps use Opus.

### Repeated audio packets

A client that sends `x-rl-audio.redundancy:1`, as Nightjar does to a host that offers
`a=x-rl-audio.pcmFormats`, gets its audio data packets twice while the network loses
packets: from a loss report (`0x5539`) with at least 1 % lost until 5 s after the last
one. The repeat is the same datagram, about 5 ms later, so the client drops whichever
copy comes second. The video encoder gives up the bitrate the repeats need, and there
are none while they would need more than an eighth of the video's bitrate, which is
about a tenth of the client's. Stereo PCM, for example, is repeated from about 20
Mbit/s.

## Live bitrate

A paired client may change the encoder bitrate of its own stream without
reconnecting:

```text
GET /bitrate?bitrate=20000   (HTTPS, paired client certificate)
<root status_code="200"><bitrate>20000</bitrate></root>
```

This is the runtime call that Vibepollo and Foundation Sunshine define;
Nightjar sends it from its stream menu and automatic bitrate. `bitrate` is in kbps, like `x-ml-video.configuredBitrateKbps`, and
the reply's `<bitrate>` is the rate the encoder accepted: the profile's maximum
may lower it, PyroWave is bounded by the host's Ethernet link
([link bound](PYROWAVE.md#bitrate-and-bandwidth)), and PyroWave's per-frame
budget is aligned down to 4 bytes.

| Status | `<bitrate>` | Cause |
| --- | --- | --- |
| 200 | accepted kbps | Applied from the next encoded picture. If no picture is encoded within a second (a static VRR scene), the reply carries the requested kbps and the change applies with the next picture. |
| 400 | 0 | `bitrate` missing, zero or above 4294967 kbps. |
| 404 | 0 | No video is streaming, or the caller's certificate does not own the session. |
| 409 | 0 | A reconnect is in progress, a newer request or reconnect replaced it, or the encoder refused the rate (a PyroWave frame budget outside 1 KiB to 3 MiB). |

Errors use the GameStream convention of HTTP 200 with the status in the XML.
Changes belong to the stream's authorization generation: a reconnect
negotiates its bitrate in its own ANNOUNCE and discards an unapplied request.
Plain HTTP does not serve `/bitrate`.

During a stream, a paired client's `/serverinfo` reports the encoder rates as
`<RustHostEncoderBitrateKbps>` (current) and
`<RustHostInitialEncoderBitrateKbps>` (negotiated), Rubylight's names, which
Nightjar's automatic bitrate starts from.

## Vibepollo extensions

Clients built for Vibepollo, such as Nightjar, enable a group of features when
`/serverinfo` carries `<FrameLimiterSupported>`, whatever its value. Pyroshine
always sends it, with the configured default `[frame_limit]`:

| Element | Value |
| --- | --- |
| `FrameLimiterSupported` | `1` |
| `FrameLimiterEnabled` | `1` unless `mode = "off"` |
| `VirtualDisplayFrameLimiterEnabled` | `1` for `mode = "stream"` |
| `FrameLimiterFpsLimitMilliHz` | `fps` × 1000 for `mode = "custom"`, else `0` |
| `VirtualDisplayCapable`, `VirtualDisplayDriverReady` | `1`: every Game Mode session has its own output at the client's size and rate, and Desktop Mode streams a virtual output |
| `VirtualDisplayHDRCapable` | `1` when a 10-bit encoder (HEVC Main10, AV1 Main10 or PyroWave HDR) passed its probe |

The features it unlocks, all served here:

- `clientVrrRequested=1` at launch and resume, which selects VRR capture.
  Nightjar sends it, with its VRR setting on, only to a host that also reports
  a virtual display. Desktop Mode keeps the fixed refresh clock.
- The Moonlight V+ build that follows Foundation Sunshine uses local
  presentation settings and omits the VRR request. For its paired device,
  select **Moonlight V+ for PC** with **Automatic** or **Foundation Sunshine**
  compatibility for [host-controlled capture pacing](PIPELINE_OPTIMIZATION.md#capture-pacing-and-source-timing).
  An explicit `clientVrrRequested=0` keeps fixed pacing. The original host VRR
  setting gates both client-requested and Foundation-compatible capture.
- A virtual display request (`virtualDisplay=1&scaleFactor=`) is accepted and
  needs nothing further; the output scale comes from the application's
  configuration. Nightjar on Android then asks for the stream in its window's
  shape.
- Decimal refresh rates (see [display modes](#display-modes)).
- `/bitrate` (see [live bitrate](#live-bitrate)).
- Host-confirmed replacement. Such a client launches a different application
  without `/cancel`. Pyroshine answers the first such `/launch` with status 410
  and Vibepollo's exact prompt, `An app is already running. Launch this app
  again within 60 seconds to confirm that you want to close it.`; the client
  asks its user and repeats the request. A repeat from the same client
  certificate, for the same application and the same running session, within
  60 seconds stops the running application and launches the new one. Any other
  request re-arms the prompt. A paired client launching the running application
  receives the existing session response. See [GameStream client authentication](SECURITY_ADMINISTRATION.md#gamestream-client-authentication)
  for the HTTPS requirements.

## Nightjar extensions

Nightjar enables these from fields that Rubylight defines. Pyroshine serves
them as follows:

| Element | Pyroshine |
| --- | --- |
| `<ControllerIdentityVersion>1` in `/serverinfo` | Nightjar then sends each controller's USB identity before its arrival, which selects the native virtual model (see [client identification](NATIVE_CONTROLLERS.md#client-identification)) |
| `x-ss-video[0].pyrowaveLinkMbps`, `x-rl-video[0].clientWireless` in ANNOUNCE | The client's wired link speed, or its wireless route, for the pacing of [PyroWave](PYROWAVE.md#transport-pacing-and-diagnostics) and of [H.264, HEVC and AV1](PIPELINE_OPTIMIZATION.md#pace-of-h264-hevc-and-av1-on-a-known-link) |
| `x-rl-video[0].recvBufKiB` in ANNOUNCE | The size of the client's receive buffer for video. H.264, HEVC and AV1 frames are sent at the link's speed only to a client that reports at least 1024 KiB |
| `a=x-rl-control:0x5530` in DESCRIBE (Game Mode) | Nightjar sends display phase lock reports on the control stream, and the capture clock times frames to reach it just before its display latches (see [display phase lock](PIPELINE_OPTIMIZATION.md#display-phase-lock)) |
| `a=x-rl-control:0x5536,0x5537,0x553d` and `a=x-ss-video.captureTiming:1` in DESCRIBE, `<HardwareMetricsVersion>1` and `<PipelineRatesVersion>1` in `/serverinfo` | Host readings for the client's [statistics overlay](#statistics-overlay) |
| `a=x-rl-control:0x5540,0x5542` in DESCRIBE (Game Mode), `<CursorShapeVersion>3` in `/serverinfo` | Nightjar draws the [pointer](#pointer-drawn-by-the-client) itself, and its automatic mouse mode works |
| `a=x-rl-control:0x554b` in DESCRIBE (an application that can be paused), `<QuickSuspendVersion>1` in `/serverinfo` | Nightjar offers to [pause the game](#pausing-the-game) |
| `<LaunchCurtainVersion>1` in `/serverinfo`, `a=x-rl-control:0x5548` in the DESCRIBE of a launch or resume that sent `rlLaunchCurtain=1` (both only with `[stream].launch_curtain`) | Nightjar [covers the stream](#launch-curtain) until the game's window is in front |
| `<KeyboardLayoutVersion>1` in `/serverinfo`, `a=x-rl-control:0x553e` in DESCRIBE (Game Mode; both only with `[compositor.keyboard].layout = "client"`) | Nightjar tells the [layout of its keyboard](#keyboard-layout) |
| `<AudioCodecs>` and `<AudioHiResPcmVersion>1` in `/serverinfo`, `a=x-rl-audio.*` in DESCRIBE | [Lossless sound](#lossless-sound), [Rubylight Dolby audio](#rubylight-dolby-audio) and [repeated packets](#repeated-audio-packets) |
| `<SessionCiphers>` in `/serverinfo`, `a=x-rl-cipher` in DESCRIBE | [ChaCha20-Poly1305](#session-cipher) instead of AES-128-GCM, and [authenticated audio and microphone packets](#authenticated-audio), for a client that asks for them |
| `<PenBarrelRollVersion>1` in `/serverinfo`, `a=x-ss-general.penBarrelRoll:1` in DESCRIBE (Game Mode) | Pen packets may carry the pen's rotation about its own axis (input packet `0x5500000B`) |
| `<HostPlatform>linux` in `/serverinfo` | Nightjar names keys as Linux does and offers its Linux shortcuts |
| `<ControllerPreparation>1` in `/serverinfo` | Nightjar lists its controllers in a launch (`rlControllers`), whose pads are [made before the application starts](#controllers-at-the-launch) |
| `<GamepadOverrideVersion>1` in `/serverinfo` | Nightjar names the pad picked for a game (`rlGamepad` in a launch or resume) |
| `<PairingPakeVersion>1` in `/serverinfo` (while pairing is on) | Nightjar [pairs over SPAKE2](#pairing) |
| `<NativeApiVersion>1` in `/serverinfo` for a paired client over HTTPS, else `0` | Nightjar reads the games and the session from the [native API](#native-api) |
| Box art | `/appasset` answers 404 for an application without artwork or an unknown application, which Nightjar reads as "no cover" and fills from its own sources. A malformed request answers 400 |

Record-framed PyroWave frames too large for uniform FEC keep parity on their
critical prefix, the layout Nightjar's receiver expects (see
[FEC policy](PYROWAVE.md#fec-policy)).

### Pointer drawn by the client

Nightjar's `docs/protocol/cursor-shape.md` defines the messages. A client asks
with `0x5540`. From then on frames carry no pointer, and the host sends:

| Message | Contents |
| --- | --- |
| `0x5541`, reliable | Hide, the client's default arrow, or an image: RGBA at the size it has in the stream, shrunk to the edge the client takes (at most 127 pixels). An image goes once while it is among the last 32 |
| `0x5542`, unreliable | The pointer's place, and for a client that asks for the state also whether it is visible and the area an application confines it to. A change of visibility or area also goes reliably, because the client switches between absolute and relative input on it |

With [Cursor in video](MANAGEMENT.md#manage-clients) enabled for a paired
client, DESCRIBE omits both cursor IDs and the Qt local cursor feature flag.
The host leaves the pointer in the Game Mode picture. Nightjar's automatic
mouse switching requires the omitted state messages.

During downward live resizes, the Game Mode host limits separate cursor
images relative to the output size at the start of the cursor request.
This keeps a fixed-size game cursor from growing as the client enlarges
the smaller picture.

The state follows the application as a local mouse would:

- Hidden: the application sets no pointer or a wholly transparent image. A hide
  shorter than one refresh, as Proton makes around every `SetCursorPos`, is not
  reported (see [cursor warps](COMPOSITOR.md#game-driven-cursor-warps-and-transient-hides)).
- Confined: an active `zwp_confined_pointer_v1`, which XWayland and Wine create
  for `XGrabPointer` and `ClipCursor`. An area as large as the picture counts as
  none. A pointer that is locked while visible is an area of one point.
- Put back: each time the application places the pointer itself, the state goes
  again even if nothing changed. A client recognizes mouse look with a visible
  pointer by it.

The request ends with the client: the next one sees the pointer in the video
until it asks. Browser streams and Desktop Mode always have it in the video;
Desktop Mode does not list the messages. A client without the pointer permission
still gets the pointer's state.

### Native API

`https://<host>:47984/api/native/v1/`, for the certificate of a paired client
(`webserver/native_api.rs`). Answers are JSON with real HTTP statuses; a refusal is
`{"error": {"code", "message", "setting", "retry_after_ms"}}`.

| Route | Answer |
| --- | --- |
| `GET capabilities` | This host, the features below and the client's permissions |
| `GET library` | The games of `/applist`, with an `ETag` |
| `GET session` | The session's state, its game, and what this client may do |
| `POST session/continue-here` | [Moves the game to this client](#continuing-on-another-device), which resumes it next |
| `POST session/disconnect` | Ends this client's stream. The session goes on; only a resume lets a client stream again. |
| `POST session/end` | "The game keeps running": the same in Game Mode, whose game lives in the session. In Desktop Mode it ends the session, and the desktop's applications go on. |
| `POST session/close-game` | Ends the session and its game, like `/cancel`, also [one behind a PIN](PROFILES.md#who-may-go-on-with-a-session) that is shown as `other_device` |
| `GET` or `POST session/suspend`, `POST session/resume` | [Pauses](#pausing-the-game) the game. Nightjar on Android uses only these. |
| `GET session/curtain`, `POST session/curtain/dismiss` | How far the application's start is, and [lifts the screen](#launch-curtain) that hides it. Only with `[stream].launch_curtain`. |
| `GET stream/doctor`, `POST stream/doctor/apply` | [Why frames are late](#stream-doctor), and a remedy to try |
| `GET wake` | The [network adapters](#waking-the-pc-and-the-way-to-it) that can wake the PC |
| `GET pairing/requests`, `POST pairing/approve`, `pairing/deny` | [Lets another device in](#pairing) |
| `GET power`, `POST power/restart`, `power/shutdown`, `power/hibernate` | [Turns the PC off](#turning-the-pc-off) |

Features: `library`, `session`, `session.close_game`, `session.continue_here`,
`session.quick_suspend`, `stream.doctor_v2`, `clipboard.image`, `wake`,
`session.launch_curtain` with `[stream].launch_curtain`, and
`power.restart`, `power.shutdown` and `power.hibernate` when logind allows them, and
`pairing.approve` while pairing is on.
`host_control` stands for the permission to use other devices' sessions.

These rules follow from how Nightjar reads the answers:

- Capabilities, library and session are one answer to it. If one fails, its Games
  page is empty and does not fall back to `/applist`, so they ship together.
- `/applist` has no `<UUID>`. With one, desktop Nightjar looks for a game's saved
  settings under the UUID only, and existing ones would be lost. It matches the
  library by `app_id` instead; `install_id` is derived from that ID.
- `host.unique_id` is the `uniqueid` of `/serverinfo`: another one is "a different PC".
- A client that may use another device's session sees `owner: "unknown"` and the game.
  For a game of `other_device`, Nightjar offers neither Resume nor Quit. A client
  that may not is told `other_device`, without the game.
- Two entries of one game (`game_id`) show as one, so only the first has it.
- `last_played`, `playtime_minutes` and `collections` come from the
  [launcher](APPLICATION_CATALOG.md#play-times-and-collections), and are left out when
  it does not say: `0` would mean never. Only collections change the `revision`.
- `update` is what [Steam still has to download](APPLICATION_CATALOG.md#updates) for a game:
  `state` (`waiting`, `updating` or `paused`), and `bytes_total` with `bytes_done` once
  known. Nightjar shows it with the game. The feature `library.updates` is not listed,
  because Nightjar would offer **Update now** with it, and this host takes no request to
  start an update.
- A client whose stream was ended is sent a termination first. Otherwise it takes that
  for a lost connection and reconnects.

### Stream Doctor

`GET stream/doctor` tells the client that receives the stream which stage made frames
late in the last 30 seconds (`session/doctor.rs`). Nightjar combines it with what it
measures itself.

| Stage | Of each frame's statistics |
| --- | --- |
| `capture` | Age of the content when captured, wait in the capture channel |
| `convert` | Import, color conversion, submission |
| `encode` | Wait for the encoder's input slot, encoding |
| `packetize` | Packetizing, wait for the sender |
| `send` | Sending, which is paced over a part of the frame time |

- A frame is late when it took at least half a frame time longer than the median. Each
  stage's loss is what it took beyond its own median in those frames. No stage is named
  when all lost less than one frame time together.
- Frames are collected from the first request until a minute after the last one. The first
  answer therefore has no `host_stages`.
- The only remedy is `bitrate_stepdown`: a fifth less, not below 500 kbps, as `/bitrate`
  would set it. `undo` restores the bitrate unless something else has changed it since. It
  needs the permission to start applications and ends with the stream.
- `problems` names what is wrong with this client's stream now, in this order. Nightjar
  shows each with what to do about it, unless the device does not use that part of the stream.

  | Name | Meaning | Ends |
  | --- | --- | --- |
  | `sound_not_connected` | 5 seconds into the stream, no ping of the client's audio connection has come. A client that only mutes the sound keeps the connection. | With the first ping |
  | `controller_driver` | No virtual controller could be made for a controller that the client connected | When one is made, or the controller is unplugged |
  | `input_not_allowed` | The player used something that the client's [permissions](SECURITY_ADMINISTRATION.md#client-permissions) do not allow. What clients send by themselves at every start does not count; the state that Nightjar sends for a connected controller does. | 10 seconds after the last of it, or when the permissions change |

  All of them start over with a reconnect.

### Pairing

- **Link.** The web interface shows `rubylight://pair?v=1&host=&port=&otp=&pass=&id=&fp=&name=`
  as a QR code. The client pairs as usual and adds `otpauth` to the first request: the
  SHA-256, in hex, of the PIN, its salt in uppercase hex and the passphrase. A link that
  is wrong, used or expired is answered with `<paired>0</paired>` at once.
- **SPAKE2.** `PairingPakeVersion` 1 in `/serverinfo`, while pairing is on. Nightjar then pairs
  over HTTPS with the certificate that it wants to pair, also from a link
  (`webserver/pake.rs`):

  | Request | Body | Answer |
  | --- | --- | --- |
  | `POST /access/v1/pake/start` | `unique_id`, `name`, `client_msg_hex`; from a link also `otp_auth` and `salt_hex` | Once the PIN is there: `session_id`, `host_msg_hex`, `host_confirm_hex` |
  | `POST /access/v1/pake/finish` | `session_id`, `client_confirm_hex` | `{"paired": true}` |

  A refusal is `{"error": "..."}` with 400, 403 (turned away, or the PIN was wrong), 408 (nobody
  entered it) or 429 (too many attempts or requests). SPAKE2 runs over Ed25519 with the PIN as
  the password, the client as A, the host as B, and the SHA-256 of their certificates as
  identities. The host proves the key first. A proof is the HMAC-SHA256, under that key, of
  `rubylight-pair-host-v1` or `rubylight-pair-client-v1`, the client's identity and the host's.
  See [how the PIN is
  checked](SECURITY_ADMINISTRATION.md#how-the-pin-is-checked).
- **Approval.** `pairing/approve` takes `{"id", "pin"}` with the four digits of the new
  device and answers within ten seconds: its name, or `wrong_pin`, `pairing_unconfirmed`,
  `pairing_cooldown`, `pairing_ended` or `not_found`. `pairing_approve` in the
  permissions says whether the client may.
- `devicename` in `/pair` is shown to whoever approves and becomes the client's name
  unless the operator gives another. Moonlight's constant `roth` is ignored.

[Security administration](SECURITY_ADMINISTRATION.md#pairing-without-the-operators-pin)
has the limits.

### Continuing on another device

A client that may use other devices' sessions can take over a running stream. Any
`/resume` does it, Moonlight's too; `session/continue-here` is the same step by itself.

1. The client that streams gets a termination while its keys still apply. One whose
   connection only broke would come back and take the stream away again.
2. The session stays that client's until the new one resumes. For 20 seconds, its
   `GET session` says `moved_to` with the new device's name; if that one never comes,
   it says `owns_game` again and Nightjar offers the game.
3. After the resume, `moved_to` stays for two minutes or until the game moves on.

- `playing_on` names the streaming device to a client that may take over. Nightjar then
  asks before it resumes. A session that nobody streams has none, and just goes on.
- Without the permission, a client learns that its stream moved, but not where to.
- Names are those the operator gave the clients.
- A session has one stream. "Stream here too" in Nightjar's question therefore also
  moves the game.

### Turning the PC off

Sleep has its own requests, Vibepollo's (`webserver/power.rs`). To a paired client,
`/serverinfo` says whether the PC can (`PowerActionVersion`, `SleepSupported`) and
whether this client may (`SleepAllowed`).

| Step | Sleep | Restart, shut down, hibernate |
| --- | --- | --- |
| Offer, with a token for 30 seconds or the reason why not | `GET /power-actions/v1` | `GET power` |
| Confirmation; answers 202, then acts | `POST /power-actions/v1/sleep?token=` | `POST power/<action>` with `{"token": "..."}` |

- One permission covers all of them; both `sleep` and `restart_shutdown` report it.
- logind has the last word (`power.rs`). The polkit rule for it is not active by
  default: applications outside of profiles share the service's groups and the system
  bus, so they get what the rule allows. Profiles do not get the PC's system bus.
- Any session, an inhibitor of another program and, through logind, another user's
  login keep the PC on. All but the last are checked again right before it acts.
- `wake_from_off` is always false: Pyroshine does not know whether the PC wakes from
  the network, and clients then warn.

### Waking the PC, and the way to it

Both answers only report. Pyroshine changes no wake-up setting and never wakes, or puts to
sleep, anything because of them. Every paired client may read them, over HTTPS.

`GET wake` (`webserver/wake.rs`) shows a client what it needs to wake the PC later. Nightjar
stores the MAC and broadcast addresses and sends its magic packets to all of them.

| Field | Contents |
| --- | --- |
| `targets` | The PC's physical Ethernet and Wi-Fi adapters, also unconnected ones, without their names or IP addresses. Left out are bridges, containers, VPNs, Bluetooth and mobile broadband, and an unconnected adapter while it has a random address. |
| `mac`, `broadcasts` | The adapter's MAC address, and the broadcast address of each of its IPv4 networks. An adapter in a bridge or bond has those of the bridge or bond. |
| `route`, `primary` | Whether the client came in through this adapter; over a VPN none is the route. `primary` is that adapter's MAC, else a connected one's. |
| `state` | Whether the PC lets the adapter wake it: `ready`, `experimental` (Wi-Fi), `needs_setup`, or `unknown`. The adapter's wake-on-LAN mode itself is only for root to read; Linux allows the adapter to wake the PC while it is on. To turn it on: `sudo ethtool -s <adapter> wol g`. |
| `system` | How the PC suspends: `sleep` is `s3` for suspend to RAM, and `modern_standby` is true for the lighter suspend to idle. `hibernate` says that the kernel can. |

`GET /api/network-path` (`NetworkPathVersion` 1 in a paired client's `/serverinfo`,
`webserver/network_path.rs`) says how Tailscale reaches the client that asks: `direct`,
`relay` (Tailscale's servers), `peer_relay`, or `unknown`.

- It is `unknown` for a client without a Tailscale address, without the `tailscale` command in
  the service's `PATH`, and when Tailscale does not answer within two seconds.
- Tailscale is asked at most every five seconds (`tailscale status`), only for its state.
  Nothing else of its answer, such as other devices or addresses, reaches the client.

### Controllers at the launch

Some applications look for controllers only when they start, and a client's
controllers arrive only once its stream runs. Nightjar therefore lists them in
`/launch` (`rlControllers`: `index:kind:capabilities:buttons`, comma-separated).
In Game Mode their pads are made before the application starts, and belong to
nobody until the controllers arrive.

- An arrival that needs the same model takes the pad over; the application notices
  nothing. Another model replaces it. The list has no hardware ids, so that happens
  for example to a DualShock 4 when `playstation_fallback` is a DualSense.
- Clients report their controllers one after another. A pad whose controller has not
  been reported yet stays for 5 s after the client's first controller message.
- A client without the Controllers permission gets no pads.

`rlGamepad` names the pad for all of a client's controllers for this launch or
resume. It comes before `emulation` in the host's settings and the application's,
because the player picked it for this game. `sony_transport` still applies, except
that `usbip_ds5` is always a DualSense on USB. `auto` and unknown names leave the
host's choice.

| `rlGamepad` | Pad |
| --- | --- |
| `vhf_xbox`, `vhf_xbox_one`, `vigem_x360` | Xbox |
| `vhf_ds4`, `vigem_ds4` | DualShock 4 |
| `vhf_ds5`, `usbip_ds5` | DualSense |
| `vhf_switch`, `usbip_switch2` | Switch Pro |
| `vhf_steam` | Steam Controller |

### Keyboard layout

Clients send key positions, which the session's keymap turns into characters. With
[`[compositor.keyboard].layout = "client"`](CONFIGURATION.md#compositorkeyboard)
that keymap follows the layout the client reports on the control stream (`0x553E`),
when its stream starts and whenever it changes.

- XKB names (Nightjar on Linux) and Windows layout ids are used. A language is not:
  Android sends the one of its on-screen keyboard, which does not describe the keys.
- A layout this host does not know leaves the keymap as it is.
- When the client leaves, the host's keymap returns.
- A client without the Keyboard permission changes nothing.
- Every change reaches all applications, and Wine rebuilds its keyboard tables on it.
  The same layout is therefore never set twice.

### Launch curtain

With [`[stream].launch_curtain`](CONFIGURATION.md#stream) on, a client that sent
`rlLaunchCurtain=1` hears how far the start of the application is (`0x5548`).
Nightjar shows the game's cover meanwhile, instead of a black screen or Steam. The
stream runs underneath the whole time, and the player can always choose **Show PC
screen**.

| Sent | When |
| --- | --- |
| Starting | Nothing else applies. Repeated every 2 s: a client lifts the curtain when it hears nothing for 10 s. |
| Attention needed, "update" | Steam's logs say that it updates the game. |
| Attention needed, "prompt" | Steam was in front for 20 s and has not started the game: it may want a sign-in or an answer. In Game Mode all of Steam is one window, so its title tells nothing. |
| Ready | A window that is not Steam's was in front for half a second. At once for a client that comes while the application is in front, and while the player [chooses a profile](PROFILES.md#the-selection-in-the-stream). |
| Dismissed | The player lifted the screen through the native API. |
| Timed out | 45 s after the stream started, or after the choice of a profile. |

Steam's own window counts as the application when Steam itself was launched, or
once the game has ended. Nothing more is sent after ready, dismissed or timed out.

The [native API](#native-api) shows the same at `session/curtain`, from the launch on
(`preparing`, then `starting_app`, before the stream runs):

- `POST session/curtain/dismiss` lifts the screen for the client that owns the session. It
  needs no other permission, as ending its own session does not, and repeating it is safe.
  Nightjar sends it for **Show PC screen**, after it lifted the screen itself.
- It holds for that client's later streams, so a reconnect does not cover the start again,
  and ends when another client takes the session over.
- A client without the permission to use other devices' sessions is told of another one's
  curtain what it is told without a session.

### Pausing the game

The client asks on the control stream (`0x554B`: query, pause or resume), and the
host answers with the state, or says why it refused. After a client's first
request it also hears of changes it did not ask for.

A pause freezes the application sandbox's cgroup, so it covers everything the
application started, Steam and its helpers included, and takes well under a
millisecond. Pyroshine's own processes, XWayland among them, are outside it: the
stream stays connected and shows the last picture.

- Input is dropped while the application is paused, and what the client holds is
  released before. A paused application reads nothing, so its connection to the
  compositor would otherwise fill up and be closed. New controllers are still
  added.
- The pause outlasts the client. The next stream of the session resumes the
  application.
- Disconnecting does not pause the application by itself, unless the operator sets
  [`[stream].pause_after_disconnect_secs`](CONFIGURATION.md#stream). That needs
  nothing from the client. The wait begins when the client leaves and ends when a
  client starts a stream; `/resume` alone starts it again.
- Stopping the session resumes it first, so it can save and exit by itself. If
  Pyroshine is killed, its service ends the application as always; a frozen
  process does not escape that.
- `0x554B` is offered only when the sandbox has a cgroup of its own, which needs a
  delegated one (`Delegate=yes`, as in the packaged service). Desktop Mode does
  not offer it.

Nightjar on Android pauses through the [native API](#native-api) instead of the
control stream.

### Statistics overlay

A client that shows statistics asks for each of these on its own. Without a
request, or without the ANNOUNCE opt-in, nothing is sent and no sensor is read.

| What | How | Contents |
| --- | --- | --- |
| Capture time per frame | `x-ml-video.captureTiming:1` in ANNOUNCE | 8 bytes (little-endian microseconds) after the 8-byte video frame header, in the first shard of every frame of every codec. The header's last-shard length and PyroWave's critical packet count include them |
| Clock | Control `0x5510` (8 bytes: the client's time), answered with `0x5511`; or `0x5537`, answered with the same type | The client's time, then when the host received the probe and when it answered. No answer before the video stream runs |
| Time per picture | Control `0x5536` | A report about every 50 ms with up to 17 pictures: from the content time to the last packet in the socket, split into the wait for the encoder (with the capture and conversion inside it), the encode and the send. Replayed and partly sent frames have no record |
| Frame rates | Control `0x553d`, every 0.5 to 10 s | Frames the application presented, captured, given to the encoder, sent, and encoded again without new content |
| CPU and GPU | `GET /api/hardware-metrics` (HTTPS, paired client certificate) | JSON with the CPU load and the stream's GPU: load, encoder load, clocks, temperatures, power and video memory. At most one reading per second; a sensor the GPU lacks is left out |

All times are microseconds since the RTP clock's origin of the client's epoch
(`video::transport::rtp_clock::MediaClock`), because Nightjar mixes them with
RTP timestamps when one is missing. They start over with every reconnect.

A picture's time starts when its content became current
(`ExportedFrame::source_time`), not when the game began to draw it: under fixed
pacing that is the refresh deadline it was sampled at, under VRR pacing the
moment the finished picture arrived. The overlay's latency therefore includes
capture, encoding, network, decoding and the display, but not the game.

`/api/hardware-metrics` answers with a JSON `error` and status 409 unless the
calling device owns the session and has negotiated its stream, and 503 when the
sensors do not answer within 1.5 seconds. Nightjar stops asking after a 403, 404
or 409. The CPU load is missing from the first sample, since it is an average
since the previous one.

`0x5536`'s request also says whether the client wants a slower game's pictures
repeated; Pyroshine ignores it, as hosts before Rubylight 8.1 do. Nightjar on
Android sends the request only to a host that names itself Rubylight, so it
shows no time on the PC for Pyroshine.

## Moonlight Qt V+ local cursor in Game Mode

For a paired Qt V+ device, select **Moonlight V+ for PC** under
**Clients → Settings**. Set **Compatibility** to **Automatic** or
**Foundation Sunshine**. On the next launch or resume, DESCRIBE adds `0x40` to
`x-ss-general.featureFlags`. The client requests video or local cursor mode
with the version 1 `0x5509` message on encrypted control.

In an SDR stream, **Absolute + local cursor** lets Qt draw the pointer. The
compositor stops drawing that pointer in video and sends its visible shape
and hotspot as reliable BGRA updates. The image follows the host's output
scale, fits within 256×256, and is rebuilt by Qt at its display scale where
supported. Qt places the pointer from local mouse input. Games that draw a
cursor into their own picture can hide the system pointer as usual. Cursor
surfaces that the host cannot read use its default arrow. Selecting video
cursor mode or leaving the stream releases the local cursor state.

An HDR negotiation keeps the pointer in the video through SDR and HDR scenes,
using the compositor's SDR reference white. If Qt requests local mode in this
case, the host sends a hidden local cursor. For immediate video cursor
presentation at HDR startup, select **Absolute + video cursor** in Qt. Qt
can briefly show its default arrow while it waits for the host and applies the
hide. Enhanced, standard Moonlight and Desktop Mode continue using video
composition.

## Validation

Automated:

```sh
cargo test -p moonshine-core --lib -- app_scanner::catalog webserver steam_instance steam_game session::negotiation session::stream::video::rate
```

- `webserver::applications::app_list_tests`: the `/applist` document.
- `app_scanner::steam::tests` and `app_scanner::service::tests::steam_shortcuts_*`:
  saved shortcut launch IDs, custom art, profile/file watches, catalog refresh,
  rename stability and retention during failed reads.
- `webserver::security_tests::serverinfo_advertises_client_feature_versions`.
- Native API: `native_api::tests`, `native_api_tests` and
  `control::tests::enet::a_dismissed_client_leaves_the_session_running`.
- Controllers: `input::tests::ownership_tests::pads_made_at_the_launch_are_taken_by_their_controllers`
  and `the_clients_pad_comes_before_the_hosts`.
- Color range and SDR matrix:
  `rtsp::tests::negotiation_domains::the_colour_mode_picks_the_range_and_the_sdr_matrix`,
  `format::tests::bt601_is_the_matrix_of_sdr_frames_only`, `pipeline::color::tests`
  (what each frame is converted with and what the stream says, HDR frames included) and
  `convert::tests::reference_matches_published_bt601_code_values`. On a GPU,
  `bt601_stream_decodes_to_its_source_on_gpu` and its `vaapi_` and `nvenc_` siblings
  encode such a stream with each codec, compare the decoded planes with the reference,
  read back what the stream says, and let `ffmpeg` convert it to RGB again.
- Session cipher: `stream::cipher::tests` (keys as Nightjar derives them),
  `rtsp::tests::negotiation_domains::only_offered_ciphers_are_negotiated`,
  `packetizer::tests::a_running_epoch_follows_the_clients_cipher`,
  `control::tests::control_cipher_follows_the_clients_choice`,
  `audio::encoder::tests::no_counter_is_used_twice_under_a_key`,
  `audio::encoder::tests::authenticated_packets_fit_and_can_be_repeated_and_repaired` and
  `audio::microphone::tests::authenticated_packets_play_once`.
- Keyboard layout: `control::keyboard_layout::tests`,
  `compositor::keyboard::keyboard_tests::the_keymap_follows_the_client_only_when_configured`,
  and with a GPU and Xwayland
  `xwayland_tests::the_keymap_follows_the_clients_keyboard`.
- Launch curtain: `control::launch_curtain::tests`,
  `control::tests::enet::the_launch_curtain_follows_the_window_for_a_client_that_asked`,
  `lifecycle_tests::the_launch_curtain_is_lifted_by_its_player` and
  `native_api_tests::the_launch_curtain_is_offered_when_it_is_on_and_lifted_by_its_player`.
- Pausing: `sandbox::freezer::tests`, `control::pause::tests`,
  `control::tests::enet::a_paused_game_gets_no_input_and_runs_for_the_next_stream`,
  `control::tests::enet::an_abandoned_game_is_paused_until_the_next_stream`,
  and with a real sandbox
  `application::tests::sandbox::a_paused_application_stands_still_and_exits_cleanly`.
- Pointer: `control::cursor::tests` (wire formats, image cache, delivery),
  `client_cursor::tests`, `capture::cursor::tests`,
  `control::tests::enet::the_pointer_is_separate_only_while_the_client_draws_it`,
  and on a GPU with XWayland
  `xwayland_tests::a_client_that_draws_the_pointer_follows_the_application`.
- Statistics overlay: `control::overlay::tests` and `video::pipeline_rates::tests`
  (wire formats, stages within the total, batching),
  `control::tests::enet::the_overlay_is_answered_per_client`,
  `rtp_clock::tests::the_media_clock_follows_the_epoch`,
  `packetizer::tests::capture_times_*` and
  `webserver::security_tests::hardware_metrics_need_the_callers_own_stream`.
- `session::steam_game::tests`: log parsing from real Steam lines, the state
  machine, tailing across partial writes and rotation, read bounds, and the
  observer ending with the session.
- `webserver::security_tests::session_view_reports_steam_game_state_with_the_running_game`.
- `session::steam_instance::tests`: Steam command detection, process
  detection by user and state, hooks and Desktop Mode exemptions.
- `session::negotiation::tests::fractional_and_millihertz_refresh_rates_round_to_hertz`
  and `webserver::security_tests::malformed_launch_and_resume_values_change_nothing`:
  the three refresh forms and their rejections.
- `rtsp::tests::explicit_sdr_launch_turns_ten_bit_dynamic_range_into_sdr`,
  `rtsp::tests::profile_axes_follow_dynamic_range_and_chroma` and
  `session::manager::lifecycle_tests::requested_hdr_mode_follows_the_launch_then_each_resume`:
  10-bit SDR from an explicit `hdrMode=0`.
- `webserver::security_tests::live_bitrate_requires_a_paired_caller_and_its_own_stream`
  (paired HTTPS only, value domain, no stream, foreign peer) and
  `session::stream::video::rate::tests` (coalescing, generation scoping,
  failure reporting).

Manual, on a host with Steam installed: with the desktop Steam running,
launching a Steam game from a client reports `steam_already_running` and the
game does not open on the desktop; with it closed, the game streams.

Manual, with a real client: change the bitrate from Nightjar's stream
menu during an H.264, HEVC, AV1 and PyroWave stream and confirm the encoder rate in the
session log (`Client changed the live bitrate`) and the client's statistics.
Stream from Artemis on a 59.94 Hz display and confirm a 60 Hz session.
Turn on Nightjar's 10-bit SDR setting with HDR off, stream HEVC and AV1, and
confirm `bit_depth=10` with `hdr=false` in the session log and an SDR picture,
then disconnect and resume.
