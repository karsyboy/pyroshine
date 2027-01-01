# Reconnect and stream reconfiguration validation

## Setup

Use the intended installed server/PyroWave build and record host/client
revisions, GPU/driver and starting settings. Confirm initial launch has audio,
video, correct mode metadata and working input before testing resume. For the
negotiation/epoch contract see [ARCHITECTURE.md](ARCHITECTURE.md#session-lifecycle-and-negotiation).

## Mode matrix

For each row, launch the first mode, confirm video and audio, disconnect the
Moonlight client without cancelling the host session, select the second mode,
and reconnect to the still-running session.

| Initial stream | Reconnected stream |
| --- | --- |
| 1920x1080 SDR H.264 | 3840x2160 SDR H.264 |
| 3840x2160 SDR HEVC | 3840x2160 HDR HEVC |
| HEVC 4:4:4 10-bit PQ | HEVC 4:2:0 10-bit PQ |
| Nightjar HEVC Main10 PQ packed 4:4:4 with HDR10+ | Same packed mode with HDR10 static, then HDR10+ again |
| 3840x2160 HDR HEVC | 3840x2160 HDR AV1 |
| PyroWave 4:2:0 8-bit SDR | PyroWave 4:4:4 10-bit HDR |
| Qt V+ Foundation PyroWave 4:2:0 full-range SDR | Qt V+ Foundation PyroWave full-range PQ or HLG |
| Qt V+ Foundation PyroWave 4:2:0 full-range PQ or HLG | Nightjar record-framed PyroWave or HEVC Main10 PQ |
| Foundation PyroWave 4:2:0 full-range PQ | Foundation PyroWave 4:4:4 limited-range PQ with a client that requests it |
| Any supported mode | The identical mode |
| Any supported mode | Same codec/resolution/HDR with a different bitrate |
| Any supported mode | Same resolution with a different FPS |
| Stereo | Supported 5.1/7.1/7.1.4 audio layout |

Repeat reversible mode changes in both directions, including HDR back to SDR
and surround back to stereo. Where the client exposes them, also vary packet
size/encryption and exercise codec/chroma/bit-depth changes independently.
With a client that exposes YCbCr range, repeat HEVC PQ with full and limited
range at the same chroma and verify both the new VUI and decoded levels.

Before client testing, `moonshine-bench --reconnect-cycles 100` and `--cycles 100`
([lifecycle cycles](BENCHMARKING.md#lifecycle-cycles)) exercise the same
backend transitions on the host without a client.

## Acceptance

For every changed-mode reconnect, verify:

- the launched host application remains running;
- no black screen occurs and the first displayed frame is independently decodable;
- the Moonlight statistics/decoder report the newly requested resolution, FPS,
  codec, bit depth, chroma, HDR state, and bitrate as applicable;
- the compositor advertises the new resolution and refresh rate to the app, and
  the application's main window (for example Steam Big Picture or a fullscreen
  game) is resized to the new resolution rather than scaled from the previous one;
- audio resumes, including a stereo/surround change when tested;
- final cancellation stops encoder, compositor and UDP tasks and releases input
  devices/resources; a new launch then succeeds.

A client disconnect without cancellation is intentionally allowed to retain the
host application/session for resume. Check retained-session behavior separately
from final teardown; disconnect alone does not imply every host task must exit.
The same applies to a client that vanishes without disconnecting (killed
Moonlight, suspended laptop, pulled network): after `[stream].timeout` the log
shows `Control peer sent no ping within the stream timeout; detaching it and
retaining the session for resume`, and the application must still be running
well past several timeouts and resumable.

During disconnect, verify `Control peer disconnected; paused media delivery and released input for
resume` when ENet reports the active peer disconnect. A UDP PING discovers an
endpoint but cannot bypass a paused epoch. Only PINGs from the client of the
latest launch/resume are accepted (with its `X-SS-Ping-Payload` when the client
supports session IDs), so a delayed PING from a previous connection or another
host cannot redirect the resumed stream. A resume also disconnects the previous
generation's control peer without pausing the new epoch. RTSP ANNOUNCE pauses audio and video for every
reconnect; PLAY waits for ordered encoder/key/sample/FEC reset and transport activation
before completing, including identical-mode resumes. Dropped paused batches must
still release PyroWave's send completion/capture credit.

For a client that sends a dynamic HDR offer, repeat the same ANNOUNCE body after
PLAY and verify that the accepted format and reason are identical and the
stream keeps running. Resume with a new renderer or no offer and verify that
the new generation has its own response. The first ANNOUNCE of that generation
still passes through the media pause barrier. On an eligible NVENC HEVC PQ
stream, switch between HDR10+ and base only in both directions. Verify that
the video epoch changes and that the first eligible IDR carries only the new
epoch's metadata. An identical HDR10+ resume continues with fresh frame
measurements and restarted counters.
Repeat between HEVC 4:2:0 and 4:4:4 when both profiles were probed on NVENC.
Read the chroma from the new SPS and verify HDR10+ on its first eligible IDR.
Repeat the base and HDR10+ transitions on a host with a verified AV1 Main10
encoder. Verify the AV1 sequence header and first key frame, including the
T.35 metadata OBU in the dynamic case. Repeat HEVC → AV1 → HEVC with a client
that supports both profiles.

For HLG, reconnect with the same settings, then change HLG → PQ → HLG.
Read each epoch's first IDR for transfer, range and static metadata.
Check the new control peer receives HDR enabled with zero static metadata
in HLG and that PQ resumes with its own metadata. Include an unsupported
HLG offer and verify ANNOUNCE rejects it before PLAY. On a host that probes
both chroma profiles, repeat the HLG cycle for HEVC 4:4:4 in each sample range.

With the host's Dolby Vision setting off, offer 8.1 on PQ and 8.4 on HLG.
Verify that each stream keeps its base and carries no RPU. Verify HDR10+
remains selectable when offered on PQ.

Enable **Dolby Vision** in **Settings → Video → Picture** and restart Pyroshine.
Repeat with limited-range HEVC Main10 4:2:0 on NVENC. Verify one NAL 62 on
the first native PQ IDR, no RPU on SDR or an unoffered profile, and fresh metadata after an identical resume
or resize. After losing a frame, read from the next RPU-bearing IDR with an
independent decoder. Repeat with Direct Surface absent and with a base-only
resume to verify the fallbacks.

For explicit SDR Auto HDR on HLG, compare disabled, Vulkan ITM and TrueHDR
with the same SDR ramp, late overlays and a native HDR source. Verify the
same HLG VUI across content changes, a fresh effect decision on resume and
the reference white when the peer vetoes expansion. Include a separable
overlay and an inseparable overlay, and resume between limited 4:2:0 and
any other available HLG profile. With Dolby Vision 8.4, verify that the
encoder continues to receive the unexpanded, measured base.


For profile 8.4, offer mask 16 with HLG and Direct Surface. Verify HLG
VUI and one RPU on the first IDR at launch and again on identical resume.
Change the stream from 8.4 to 8.1 and back with matching offers, then
resume with base only. Check the transfer, RPU reshaping and absence of
RPU in the base-only epoch. Repeat with full range or 4:4:4 and check the
ordinary HLG base. Finish with a standard PQ client and check teardown.

Leave the desktop still during disconnect, then reconnect without moving the
pointer or typing. The first recovery frame must wait for StartB and the current
client's video PING, and capture must retain the newest producer picture while
delivery is paused. Repeat with a delayed video PING and with the PING arriving
before PLAY; neither ordering may require another desktop redraw to show video.

With the same game and stream format, alternate a Game Mode client that
requests VRR capture with one that leaves out the request. Check the original
request and the selected capture mode for each authorization. Repeat with an
identical resume from a static scene, a changed FPS, and a live mode change
from a client that supports it. With **Moonlight V+ for PC** selected as the
paired client's family, omit the VRR request and verify presentation-driven
capture with **Automatic** and **Foundation Sunshine** compatibility, and fixed
capture with **Standard**. With `[compositor] vrr_capture = "off"`, verify fixed
capture both with an explicit request and with **Foundation Sunshine**.

Repeat PyroWave → PyroWave, PyroWave → HEVC, HEVC → HEVC and HEVC →
PyroWave → PyroWave while the same game remains running. Inspect client frame
loss, presentation cadence and visible micro-stutter, as well as average host FPS.

For the identical-mode reconnect, verify that logs contain
`Reconnect stream configuration unchanged; using fast resume path`, frame and
RTP counters restart at the client-visible epoch, and the first frame is an IDR
(or the equivalent independent PyroWave frame).

For a changed mode, verify that `Reconnect negotiation received` lists the
changed fields, the compositor logs `Reconfigured live compositor output` only
when resolution, refresh rate or HDR changed (a codec, bitrate, chroma or
transport change keeps the live output), and the video/audio epoch recreation
log appears before packets from the new epoch.

With `[stream.video] log_stats = true`, compare the `Video capture cadence`
summaries of the initial stream with those after each reconnect, while the same
scene keeps rendering. Capture interval p95/p99 should stay near the refresh
interval, `same_slot_captures` at zero, and the share of captures covering
exactly one commit unchanged; Moonlight's average FPS alone cannot show uneven
sampling.

### Packed full chroma

In Game Mode, request an advertised packed HEVC or AV1 carrier and verify
the displayed size, 4:4:4 reconstruction and selected color range. Keep
the same stream settings on resume, then resume twice at the same viewport,
turning packing off and back on. Check for an encoder epoch and IDR on
each packing change. Change the viewport with packing enabled and verify
the carrier's padded dimensions and the displayed image. Request an
unsupported packed size and check that RTSP refuses it before the running
stream changes and the client can retry with ordinary 4:2:0.

## Epoch and failure checks

During changed-mode negotiation, verify old frames/packets do not appear after
new-epoch activation. Repeat disconnect/reconnect several times and inspect
resource counts for accumulating buffers, imports, fds or input devices. Check
input release/recreation and HDR metadata alongside visible video/audio.

Resume a session whose client completed PLAY but never sent `StartB` (quit
the client right after the stream window appears), once with unchanged and
once with changed settings; both must complete without waiting for the old
client. `moonshine-bench --reconnect-cycles N --reconnect-before-start`
automates this against the real pipeline. After a `/resume` from another
client, the previous client must stop receiving video and audio before the
new client's ANNOUNCE.

Exercise cancellation while waiting for negotiation/start and during active
sending. Unsupported negotiations must fail cleanly rather than silently change
codec/format; confirm the host can recover through the normal lifecycle. Record
which failure paths were automated, exercised live or left unperformed.

Teardown is ordered and complete ([session ownership](ARCHITECTURE.md#session-ownership-and-shutdown)):

- cancel during application start (including a launch that outlives the HTTP
  timeout), before `StartB`, during a reconnect and while streaming; each must log
  `Session stopped; ready for a new session.`, leave no application sandbox
  (`pgrep -f __moonshine-sandbox-init` finds nothing) and free the
  video/audio/control UDP ports, and an immediate relaunch must succeed;
- quit the application while cancelling: one teardown, one sandbox stop;
- a duplicate or early PLAY is rejected and leaves the retained application running;
- a reconnect whose reconfiguration fails (for example an HDR mode the
  compositor cannot apply) ends the session, application included, rather than
  continuing with partially changed settings;
- stop the service during streaming: it exits only after the application's sandbox stopped, within
  the 25 s teardown deadline.

Unit tests of reconnect decisions and epoch barriers do not prove remote-client
resume. Include relevant [compositor checks](COMPOSITOR.md#validation-and-runtime-checks)
and [GPU matrix](PYROWAVE.md#validation-matrix), reporting hardware/client coverage.

## Audio and controlling-peer input

For same-mode resume, repeat with unchanged keys and fresh keys. Play recognizable
PCM before/after the disconnect. Verify silence after Pause acknowledgment even
when PING discovers the next endpoint; the first new audio must use its current
key, channel layout, 5/10 ms duration and restarted sequence/FEC group. Change
quality, stereo/5.1/7.1/7.1.4, Opus/PCM and duration independently and together.
For [Foundation audio](CLIENT_INTEGRATION.md#foundation-audio-in-game-mode),
test stereo and 5.1, PCM at 5 ms and available AC-3/E-AC-3 at 32 ms. Resume with
the same codec, switch codecs and layouts, then resume from a standard Opus
client. Verify frame sizes, millisecond timestamps, CBC/FEC recovery and that
the first packet uses the new epoch. Pulse application connections must remain
open throughout. The sink converts existing source streams to the new layout.
Applications may choose a new source format when they next negotiate playback.

For [Rubylight Dolby audio](CLIENT_INTEGRATION.md#rubylight-dolby-audio), test
a Nightjar output that offers AC-3 or E-AC-3. Verify CBC recovery with a
missing chunk, a shared RTP timestamp across each frame's chunks and reset of
the frame index on resume. Include a switch to PCM and a standard Opus peer.

Disconnect while holding a key and modifier, mouse button, touch and pen contact,
queued clipboard text, each stick/trigger and controller button. No input may remain
active after the cleanup acknowledgment. Disconnect immediately before a Home/Guide
hold deadline and during its activation rumble; no old shortcut may fire. Reconnect
with the same controller and a different subtype. Check Edge extra buttons, ordinary
DualSense, Xbox and Nintendo controllers over USB/Bluetooth, and Steam Input where
supported. Verify rumble, LED, motion requests and adaptive-trigger feedback on the
current client. Deliver a late old-peer disconnect while the new peer holds input;
it must leave that input intact. Controller devices are neutralized but stay
enumerated at ownership loss: check `/proc/bus/input/devices` keeps the same
`Moonshine` entries across a resume, that the server logs `Gamepad bound to the
controlling peer` rather than `Gamepad N connected`, and that Steam raises no
overlay (no `direct_reject_overlay` in the capture diagnostics). Reconnecting a
different subtype must still recreate the device, and a controller the new client
does not report must disappear.

For a full stop, run several launch → stream → quit cycles and confirm
`pgrep -P "$(pgrep -x pyroshine)" -x Xwayland` returns nothing and no new
`/tmp/.X*-lock` remains after each `Session stopped; ready for a new session.`;
a resume keeps the same XWayland PID and display.

## A client that changes its address

With roaming ([client integration](CLIENT_INTEGRATION.md#a-client-whose-address-changes))
no reconnect happens. Remove the client's address during a stream and add another: the log
names both addresses once, the same generation goes on, and picture, sound, microphone and
held keys continue. Repeat with PyroWave between two wired ends, and from an unencrypted LAN
stream to a WAN address: that one is refused and must end in a resume with encryption.
