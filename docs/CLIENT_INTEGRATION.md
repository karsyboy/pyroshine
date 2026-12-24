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

## Foldables and text size

A foldable that launches with `rlScreenChange=1&rlOtherScreen=WxH` finds control message `0x555e` in DESCRIBE. It
changes the picture's size first, as above, and then asks whether it has the other screen's size.

`rlDisplayScale` (100 to 500 percent) on `/launch` scales the text and controls of Qt, GTK 3 and Enlightenment
programs and of the Steam client's windows, not of games. `DisplayScaleVersion` 1 offers it. Nightjar 8.1
sends it only to hosts with a `RustHostVersion`, which Pyroshine is not, so it has no effect there yet.

## Text fields

`TextInputVersion` 1 in `/serverinfo` and control message `0x553b` in DESCRIBE, in Game Mode. A client that asks
is told when a text field takes the keyboard focus, and when none has it any more, so it can open its own
keyboard with the right layout. The client then types as always.

Native Wayland applications say so through `zwp_text_input_v3`, GTK and Qt applications on X11 through the
accessibility bus of their sandbox, which is watched only while a client asks. Games and Windows applications
say nothing, and neither does an application whose sandbox has no session bus of its own.

## Network test and jumbo packets

A paired client can test the way to it with UDP packets while no session runs: `GET /pyrowave-udp-probe`
(offered by `PyroWaveUdpProbeVersion` and three related versions in `/serverinfo`). Nightjar uses it for two
things.

- **PyroWave pace.** It sends the pace it measured as `x-ss-video[0].pyrowavePaceMbps` in ANNOUNCE. Frames are
  then sent at that pace instead of the one derived from both links.
- **Jumbo packets.** When the host's link to the client has an MTU above 1500, `MaxVideoPacket` in
  `/serverinfo` and `a=x-rl-max-packet-size` in DESCRIBE give the largest packet, at most 8192 bytes and
  `[stream.video].max_packet_size`. Nightjar asks for them only with its jumbo setting on and after the test
  passed. Video datagrams are never fragmented.

## Session cipher

`SessionCiphers` in `/serverinfo` and `a=x-rl-cipher` in DESCRIBE are a mask of what the host takes: 1
AES-128-GCM, 2 ChaCha20-Poly1305, 4 authenticated audio. A client picks with `x-rl-cipher.choice` in ANNOUNCE; without it the stream
uses AES-128-GCM, as for every other client. ChaCha20-Poly1305 is faster on devices without AES instructions.
It applies to video (when encrypted) and control, with a key derived from the launch key. The choice is made
once for a launch or resume. A value that was not offered, or a second, different choice, is refused.

With `x-rl-audio.aead:1` in ANNOUNCE, audio (when encrypted) and microphone packets use that cipher instead of
Moonlight's AES-128-CBC, each with a key of its own, and their headers are authenticated. The packet's 64-bit
counter is its sequence number below a 32-bit round, which an audio packet carries as its SSRC and a microphone
packet in four more header bytes. The host takes each audio round from the launch key's ledger
(`session/keys.rs`), so no counter repeats when a client reconnects: a stream can begin at any round. A
microphone packet counts only if its counter is above every one before it under that key.

## HDR display brightness

`HdrCalibrationVersion` 1 in `/serverinfo` offers it, for Game Mode. A client that knows its display sends
`rlHdrPeakNits` (1 to 10000), and optionally `rlHdrMaxFallNits` and `rlHdrMinMillinits` (thousandths of a
nit), on `/launch` and `/resume`. When the picture moves to another display, control message `0x5531` gives the
new values. Applications that ask for the preferred color description are told these as the target luminance,
and HDR pictures without metadata of their own get them as metadata. Without them, applications see the whole
PQ range (10,000 nits), as before. X11 has no such question, so only Wayland applications, Wine's Wayland
driver included, can use it.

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

A `/resume` of a game that runs with another Steam account than the client's own setting asks for
carries `<clientWarning>steam_account_kept</clientWarning>` and `<clientWarningMessage>`, which
Nightjar shows once the stream runs.

## Limits of one application

The operator can also [limit the stream of an application](TIPS.md#limit-the-stream-of-one-application).
Pyroshine applies the limits to the launch, the ANNOUNCE, `/bitrate` and a change of the frame
rate during the stream, and clients need nothing for it:

- **Bitrate and frame rate** are lowered as if the client had asked for less.
- **Size.** The stream keeps the size of the ANNOUNCE, because clients set their decoders up for
  it. Only the application's screen is smaller, and the encoder enlarges it.
- **HDR.** H.264, HEVC and AV1 become 10-bit SDR, so the decoder's profile stays. PyroWave
  keeps its HDR10 format and carries SDR content, with HDR mode off for clients that follow it.

A reconnect is compared after the limits, so a client that asks for the same gets a fast resume.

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

## USB devices

A client with the permission can attach its USB devices to this PC while
[`[usb]`](CONFIGURATION.md#usb) is on and the kernel's driver can be used (`usb/`).
Then DESCRIBE lists control message `0x553A`, and the native API has the feature `usb`.

1. The client asks for a device by its USB numbers and its USB/IP bus id. The answer is a
   token, or a refusal with its reason.
2. Within 30 seconds the client opens `GET /api/native/v1/usb/tunnel` with
   `Upgrade: rubylight-usbip/1` and the token in `X-Rubylight-Usb-Token`. A token works once,
   and only for the client that owns the session.
3. From the 101 answer on, the connection carries USB/IP with the client as its server. The host
   imports the device, checks its numbers, and hands the kernel's `vhci_hcd` one end of a
   socket pair.

Each device ends with its stream, when the client reconnects, or when its permission is taken
away; the client is told why. The device's nodes are shown in the application's sandbox.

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

## Dynamic range and bit depth

`/launch` and `/resume` take `hdrMode`; RTSP ANNOUNCE takes
`x-nv-video[0].dynamicRangeMode`. ANNOUNCE decides the stream:

| `dynamicRangeMode` | Request's `hdrMode` | Stream |
| --- | --- | --- |
| `0` or absent | any | 8-bit SDR |
| `1` | `1` or absent | HDR10 (10-bit, BT.2020/PQ) |
| `1` | `0` | 10-bit SDR (sRGB, BT.709 primaries), H.264/HEVC/AV1 only |

Moonlight clients send `hdrMode=1` with HDR and nothing otherwise. Sunshine
reads `dynamicRangeMode=1` as 10-bit encoding and HDR as a separate launch
choice, and Nightjar asks for 10-bit SDR that way: `hdrMode=0` outright, then
`dynamicRangeMode=1` with HEVC or AV1 Main10. The request is the one that
authorized the stream: the latest `/resume` that sent `hdrMode`, else the
launch. PyroWave has no 10-bit SDR format, so its `dynamicRangeMode=1` stays
HDR10. A codec the GPU cannot encode in 10-bit SDR is refused, as any
unverified profile is.

### HLG

`HdrFormats` in `/serverinfo` and `a=x-rl-video.hdrFormats` in DESCRIBE list the HDR
formats as bits: `1` PQ, which is HDR10, `2` HLG, and those of
[Dolby Vision](#brightness-of-each-picture). Both are sent only when there is more than
PQ, and only for Game Mode with HDR on. A client adds `x-rl-video[0].hdrFormat:2` to an
ANNOUNCE with `dynamicRangeMode=1` to get HLG; without it, or with `1`, the stream is
HDR10. A value that is not offered streams HDR10 too.

HDR pictures are then converted for BT.2100's nominal display of 1000 nits with a system
gamma of 1.2; brighter light clips. The SDR reference white is 75% of the signal. The
stream says BT.2020 and ARIB STD-B67 and carries no HDR10 metadata. SDR pictures stay SDR
with HDR mode off, as in an HDR10 stream.

PyroWave has no HLG: its scaler and sequence header know sRGB and PQ only, so the flag for
it (`0x80`) is never set.

### Brightness of each picture

With `[stream.video].dynamic_hdr`, off by default, the host measures each HDR picture of a
Game Mode stream and sends how bright it is, for screens that adapt to that. The picture
stays HDR10.

- **HDR10+** (SMPTE ST 2094-40) goes with every HDR picture of an HEVC or AV1 stream, to any
  client; a decoder that does not know it skips it. `<HdrDynamicControl>1` in `/serverinfo`
  tells that a client can send `rlHdrDynamic=0` on `/launch` or `/resume` to get none. In a
  packed 4:4:4 stream, only a client that sends `x-rl-video[0].packed444Hdr10Plus:1` gets it,
  offered by `a=x-rl-video.packed444Hdr10Plus:1` in DESCRIBE.
- **Dolby Vision** is offered in the HDR formats [above](#hlg), as `4` for profile 8.1 (HEVC)
  and `16` for profile 10.1 (AV1), and picked with `x-rl-video[0].hdrFormat`. Such a stream
  is always in limited range and never 4:4:4. Every frame carries its data.

The values come from the picture itself or the one before it, as measuring must not hold
up the frame. They follow a scene smoothly and start again when the scene changes, and the
peak rises at once. The first frame has no HDR10+; Dolby Vision starts from the mastering
display's.

SDR pictures turn an HDR10+ stream to SDR, as they do an HDR10 stream. A Dolby Vision
stream stays HDR, as its decoder needs the data in every frame: SDR white is at 203 nits.

## Full color without a 4:4:4 decoder

Few decoders take 4:4:4, and 4:2:0 blurs small colored text. *Packed 4:4:4* carries the
full color in an ordinary 4:2:0 HEVC or AV1 stream, for a client that puts the picture
together again on its GPU: Nightjar's **Sharp color**. Any encoder can make it, also one
without a 4:4:4 profile.

DESCRIBE offers it as `a=x-rl-video.packed444Version:1` and
`a=x-rl-video.packed444Modes`, whose bits name the profiles: `1` HEVC, `2` HEVC 10-bit,
`4` AV1, `8` AV1 10-bit. A client adds `x-rl-video[0].chromaPacking:1` to its ANNOUNCE.

- **The coded picture** is the width rounded up to 64 by twice the height rounded up to 8.
  The luma of its upper half is the picture's. The chroma planes hold the chroma of the
  even columns, and the luma of the lower half that of the odd ones: Cb on the left, Cr on
  the right. The viewport in ANNOUNCE stays the picture's size.
- **It has to fit the encoder.** A profile is offered only when the packed picture of the
  launch or resume's size is within the encoder's limits.
- **The stream says SDR** with the range the client asked for, whatever its samples are,
  so that no player takes the coded picture for an HDR one. With `dynamicRangeMode=1` the
  samples are HDR10 for the whole stream: SDR pictures are converted, with their white at
  203 nits, and HDR mode stays on. The HDR metadata travels on the control stream only.
- **A request that cannot be met is refused** with status 400 and a reason phrase that
  contains `packed`, by which Nightjar knows it and connects without. That goes for another
  version, H.264, PyroWave, HLG, and a picture too large for the encoder.
- **Another size during the stream** works as for other streams. If the packed picture
  does not fit at the new size, the stream keeps its mode.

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

`<AudioLayouts>15` in `/serverinfo` and `a=x-rl-audio.layout714` and
`a=x-rl-audio.layout714Hq` in DESCRIBE say that a client may ask for 12 channels:
those of 7.1, then top front left and right and top rear left and right. DESCRIBE
also has both layouts as `surround-params` in a comma form
(`12,8,4,0,1,2,3,4,5,6,7,8,9,10,11`), because the digits of the usual form end at
9. Clients without 7.1.4 look for their own channel count and skip these lines.

### Lossless sound

`<AudioCodecs>3` in `/serverinfo` and `a=x-rl-audio.codecs:3` in DESCRIBE offer PCM
beside Opus. `x-rl-audio.codec:2` in ANNOUNCE picks it: 48 kHz, 16 bits,
interleaved in Moonlight's channel order, with the FEC and encryption of Opus
packets. A packet holds 5 ms of stereo, 2 ms of 5.1 and 1 ms of 7.1 or 7.1.4, and
the RTP timestamp counts milliseconds. With `x-rl-audio.pcmFormat:48000,16`, the
only format that `a=x-rl-audio.pcmFormats` offers, a packet holds as many samples
as fit in 1200 bytes and the timestamp counts samples. The client does not wait
for an answer, so ANNOUNCE is refused with 400 for a codec or format that was not
offered.

Stereo PCM needs about 1.5 Mbit/s, 7.1 about 6.1 Mbit/s and 7.1.4 about 9.2
Mbit/s, beside the video bitrate, as Opus does.

### Repeated audio packets

A client that sends `x-rl-audio.redundancy:1` gets its audio packets twice, a few
milliseconds apart, while the network loses packets: from a loss report
(`0x5539`) with at least 1 % lost until 5 s after the last one. A repeat is the
same datagram, so a client drops whichever comes second. Repeats come out of the
client's bitrate, and a stream whose repeats would need more than a tenth of it
gets none.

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

## The first bitrate

`GET /bandwidth-probe?bytes=<n>` (HTTPS, paired client certificate) answers with that many random
bytes, 4 MiB without `bytes` and at most 64 MiB. Nightjar times it to choose the bitrate it starts
with, except for PyroWave, which has [its own](PYROWAVE.md#bitrate-and-bandwidth).
`BandwidthProbeVersion` 1 in `/serverinfo` offers it.

The host stops after three seconds. The body is chunked, so what arrived until then is a
measurement too. It answers 409 while somebody streams and 429 while two others measure; the
client then starts as if there were no probe.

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
| `x-ss-video[0].pyrowaveLinkMbps`, `x-rl-video[0].clientWireless` in ANNOUNCE | The client's wired link speed for PyroWave pacing, or its wireless route (see [transport pacing](PYROWAVE.md#transport-pacing-and-diagnostics)) |
| `a=x-rl-control:0x5530` in DESCRIBE (Game Mode) | Nightjar sends display phase lock reports on the control stream, and the capture clock times frames to reach it just before its display latches (see [display phase lock](PIPELINE_OPTIMIZATION.md#display-phase-lock)) |
| `a=x-rl-control:0x5536,0x5537,0x553d` and `a=x-ss-video.captureTiming:1` in DESCRIBE, `<HardwareMetricsVersion>1` and `<PipelineRatesVersion>1` in `/serverinfo` | Host readings for the client's [statistics overlay](#statistics-overlay) |
| `a=x-rl-control:0x5540,0x5542` in DESCRIBE (Game Mode), `<CursorShapeVersion>3` in `/serverinfo` | Nightjar draws the [pointer](#pointer-drawn-by-the-client) itself, and its automatic mouse mode works |
| `a=x-rl-control:0x554b` in DESCRIBE (an application that can be paused), `<QuickSuspendVersion>1` in `/serverinfo` | Nightjar offers to [pause the game](#pausing-the-game) |
| `<LaunchCurtainVersion>1` in `/serverinfo`, `a=x-rl-control:0x5548` in the DESCRIBE of a launch or resume that sent `rlLaunchCurtain=1` (both only with `[stream].launch_curtain`) | Nightjar [covers the stream](#launch-curtain) until the game's window is in front |
| `<KeyboardLayoutVersion>1` in `/serverinfo`, `a=x-rl-control:0x553e` in DESCRIBE (Game Mode; both only with `[compositor.keyboard].layout = "client"`) | Nightjar tells the [layout of its keyboard](#keyboard-layout) |
| `<AudioCodecs>3`, `<AudioHiResPcmVersion>1` and `<AudioLayouts>15` in `/serverinfo`, `a=x-rl-audio.*` in DESCRIBE | [Lossless sound](#lossless-sound), [7.1.4](#714-surround) and [repeated packets](#repeated-audio-packets) for a client that asks for them |
| `a=x-rl-control:0x5533,0x5535` in DESCRIBE (Game Mode), with `0x5534` while `[stream.audio].microphone` is on | The [sound of a DualSense](NATIVE_CONTROLLERS.md#dualsense-sound-and-haptics) |
| `<HdrFormats>` in `/serverinfo`, `a=x-rl-video.hdrFormats` in DESCRIBE | Nightjar picks an [HDR format](#hlg) for its display |
| `a=x-rl-video.packed444Version:1` and `a=x-rl-video.packed444Modes` in DESCRIBE | Nightjar's Sharp color gets [full color without a 4:4:4 decoder](#full-color-without-a-444-decoder) |
| `<HdrDynamicControl>1` in `/serverinfo` | Nightjar can ask for a stream [without HDR10+](#brightness-of-each-picture) |
| `<PenBarrelRollVersion>1` in `/serverinfo`, `a=x-ss-general.penBarrelRoll:1` in DESCRIBE (Game Mode) | Pen packets may carry the pen's rotation about its own axis (input packet `0x5500000B`) |
| `<HostPlatform>linux` in `/serverinfo` | Nightjar names keys as Linux does and offers its Linux shortcuts |
| `<ControllerPreparation>1` in `/serverinfo` | Nightjar lists its controllers in a launch (`rlControllers`), whose pads are [made before the application starts](#controllers-at-the-launch) |
| `<GamepadOverrideVersion>1` in `/serverinfo` | Nightjar names the pad picked for a game (`rlGamepad` in a launch or resume) |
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
| `POST session/close-game` | Ends the session and its game, like `/cancel` |
| `GET` or `POST session/suspend`, `POST session/resume` | [Pauses](#pausing-the-game) the game. Nightjar on Android uses only these. |
| `GET session/curtain`, `POST session/curtain/dismiss` | How far the application's start is, and [lifts the screen](#launch-curtain) that hides it |
| `GET stream/doctor`, `POST stream/doctor/apply` | [Why frames are late](#stream-doctor), and a remedy to try |
| `GET wake` | The [network adapters](#waking-the-pc-and-the-way-to-it) that can wake the PC |
| `GET hub/snapshot`, `PUT` or `DELETE hub/profiles/<id>`, `GET hub/covers/<app_id>` | [Hub Sync](#hub-sync) |
| `GET` or `POST files`, `GET files/content`, `GET folders`, `folders/<id>/entries`, `GET` or `PUT folders/<id>/content` | [Files](#files) |
| `GET pairing/requests`, `POST pairing/approve`, `pairing/deny` | [Lets another device in](#pairing) |
| `GET power`, `POST power/restart`, `power/shutdown`, `power/hibernate` | [Turns the PC off](#turning-the-pc-off) |

Features: `library`, `session`, `session.close_game`, `session.continue_here`,
`session.quick_suspend`, `stream.doctor_v2`, `clipboard.image`, `wake`, `hub.sync`,
`session.launch_curtain` with `[stream].launch_curtain`, `files.upload` and `files.download` with
`[files].transfer`, `folders` with a shared folder, and
`power.restart`, `power.shutdown` and `power.hibernate` when logind allows them, and
`pairing.approve` while pairing is on, and `usb` while the host takes USB devices.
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
- `last_played`, `playtime_minutes`, `collections` and `update` come from the
  [launcher](APPLICATION_CATALOG.md#play-times-and-collections), and are left out when
  it does not say: `0` would mean never. Only collections and updates change the `revision`.
  The feature `library.updates` is not listed: with it, a client offers to start the update.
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
- `problems` names what is wrong now, the most disruptive first:
  - `sound_not_connected`: the stream has run for 5 seconds and no ping of the client's audio
    connection came. Never for a browser.
  - `controller_driver`: no virtual controller could be made for one of its controllers.
  - `input_not_allowed`: within the last 10 seconds it sent input that its
    [permissions](SECURITY_ADMINISTRATION.md#client-permissions) do not allow.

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
  entered it) or 429 (too many attempts). Each side proves the key with the HMAC-SHA256 of
  `rubylight-pair-host-v1` or `rubylight-pair-client-v1` and the SHA-256 of the client's and the
  host's certificate. See [how the PIN is
  checked](SECURITY_ADMINISTRATION.md#how-the-pin-is-checked).
- **Approval.** `pairing/approve` takes `{"id", "pin"}` with the four digits of the new
  device and answers within ten seconds: its name, or `wrong_pin`, `pairing_unconfirmed`,
  `pairing_cooldown`, `pairing_ended` or `not_found`. `pairing_approve` in the
  permissions says whether the client may.
- `devicename` in `/pair` is shown to whoever approves and becomes the client's name
  unless the operator gives another. Moonlight's constant `roth` is ignored.

[Security administration](SECURITY_ADMINISTRATION.md#pairing-without-the-operators-pin)
has the limits.

### Files

With [`[files]`](CONFIGURATION.md#files) a client sends and takes files (`webserver/files.rs`).
`file_upload`, `file_download` and `shared_folders` in its permissions say what it may do.

| Route | Does |
| --- | --- |
| `GET files` | Lists the plain files of the transfer folder, with its path, the room on the disk and the largest upload |
| `POST files?name=` | Sends one file of exactly `Content-Length` bytes. Answers 201 with the name it got |
| `GET files/content?name=` | Takes one |
| `GET folders` | The shared folders for this client: `id`, `name`, and `access` (`read` or `write`) |
| `GET folders/<id>/entries?path=` | Lists a directory; `path` is relative, with `/` between names |
| `GET` or `PUT folders/<id>/content?path=` | Takes or sends one, as above. The directory must exist |

Refusals: 403 `forbidden`, `file_transfer_disabled`, `folders_disabled` and `folder_unreadable`,
400 `invalid_name` and `incomplete_upload`, 404 `not_found`, 409 `transfer_busy`, 411
`length_required`, 413 `too_large`, 507 `insufficient_storage`. A folder that is not shared with
the client answers 404, and so does whatever leads out of a folder. At most 10,000 entries of a
directory are listed. There are no ranges and no WebDAV. [Security
administration](SECURITY_ADMINISTRATION.md#file-transfer) has the limits.

### Hub Sync

Nightjar's devices keep their stream profiles on the PC, so each finds those of the others
(`webserver/hub.rs`). Pyroshine stores them in `hub.json` beside `state.toml` and does not use
them itself.

- A profile has the scope `device`, which only its device may change, or `shared`, which every
  paired client may. `PUT` and `DELETE` name the revision they start from in `If-Match`, `"0"`
  for a new profile. A newer one refuses them with 409 and `X-Hub-Current-Revision`.
- The snapshot has the client's own profiles and the shared ones. `?all_devices=1` adds those of
  other devices for a client that may use their sessions. A device is named by a digest that
  only this PC makes, not by its certificate's fingerprint.
- A device keeps up to 32 profiles of 64 KiB, and there are up to 32 shared ones. Those of a
  revoked client go with the next change.
- `covers` has the SHA-256 of what `/appasset` serves. A snapshot renders new covers for at most
  two seconds and leaves the rest to the next one.
- `host_overrides_summary` names what the PC sets: each application's
  [limits](#limits-of-one-application) (`max_bitrate`, `resolution`, `fps`, `hdr`), and for
  `app_id` 0 the client's own highest bitrate.
- `input_decks` is always empty.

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
  default: sandboxed applications share the service's groups and the system bus, so
  they get what the rule allows.
- Any session, an inhibitor of another program and, through logind, another user's
  login keep the PC on. All but the last are checked again right before it acts.
- `wake_from_off` is always false: Pyroshine does not know whether the PC wakes from
  the network, and clients then warn.

### Waking the PC, and the way to it

`GET wake` lists the PC's physical network adapters: the address for a magic packet, the
broadcast addresses of their networks, and whether the client came through them. An adapter
is `ready` when its driver may wake the PC, which it says while wake-on-LAN is on, and
`needs_setup` otherwise. Changing that takes root: `sudo ethtool -s <adapter> wol g`.

`GET /api/network-path` (HTTPS, paired client certificate; `NetworkPathVersion` 1 in a paired
client's `/serverinfo`) says whether Tailscale reaches the client directly: `direct`, `relay`,
`peer_relay`, or `unknown` for any other network and without the `tailscale` command.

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
| Ready | A window that is not Steam's was in front for half a second. At once for a client that comes while the application is in front. |
| Dismissed | The player lifted the screen through the native API. |
| Timed out | 45 s after the stream started. |

Steam's own window counts as the application when Steam itself was launched, or
once the game has ended. Nothing more is sent after ready, dismissed or timed out.

The [native API](#native-api) tells the same at `session/curtain`, from the launch on:
`preparing` and `starting_app` before the stream runs. `POST session/curtain/dismiss` lifts
the screen for the client that plays. Nightjar sends it for **Show PC screen**, so the host
stops waiting.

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
- Keyboard layout: `control::keyboard_layout::tests`,
  `compositor::keyboard::keyboard_tests::the_keymap_follows_the_client_only_when_configured`,
  and with a GPU and Xwayland
  `xwayland_tests::the_keymap_follows_the_clients_keyboard`.
- Launch curtain: `control::launch_curtain::tests`,
  `control::tests::enet::the_launch_curtain_follows_the_window_for_a_client_that_asked`.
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
- `session::stream::video::picture_protocol::tests` and
  `rtsp::tests::negotiation_domains::packed_444_is_accepted_or_refused_by_name`: what is
  offered, which format a request gets and what is refused.
  `pipeline::stream_tests` (GPU) decodes HLG and packed streams of every encoder, through
  size and format changes, and compares them with the source.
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
