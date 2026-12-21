# PyroWave compatibility and bandwidth calibration

Pyroshine accepts two PyroWave transport dialects: *native wire-v1*, used by
[Pyrolight](https://github.com/karsyboy/pyrolight), and
*record-framed*, used by Nonary-derived clients such as Nightjar. Both use the
same encoder and block format. This guide also covers the authenticated bandwidth probe that
clients use for calibration.

Native wire-v1 has exactly one production path: the pinned C API 1.1.0 encoder
returns a contiguous frame; the existing GameStream packetizer applies sequencing,
FEC and encryption; Moonlight reassembles a complete decode unit; the native
decoder validates and consumes that frame. No record adapter, partial delivery,
length prefix, padding, second encoder, or framing inference enters this path.

## Setup negotiation

PyroWave uses `bitStreamFormat:100`, upstream moonlight-common-c's
reservation, which DESCRIBE names in `x-ss-pyrowave.announceFormat`.
Pyroshine also accepts `16` from Pyrolight up to 6.2.15 and the legacy `3`,
which record clients send (see
[capability bits](PYROWAVE.md#capability-and-negotiation-extension)).
DESCRIBE adds these attributes:

```sdp
a=x-ss-pyrowave.version:1
a=rtpmap:99 PYROWAVE/90000
a=x-ss-pyrowave.bitstream:186f0393
a=x-ss-pyrowave.dialects:native-wire-v1 record-framed
a=x-ss-pyrowave.profiles:420-sdr8 420-hdr10 444-sdr8 444-hdr10
a=x-ss-pyrowave.fecBlocks:16
a=x-ss-pyrowave.linkMbps:1
a=x-ss-pyrowave.announceFormat:100
```

The profile list contains only modes enabled by startup capability checks. The
bitstream ID names a verified block-format family, independently of C API ABI
or repository revision. The native source and Granite pins remain unchanged.

Native ANNOUNCE declares version `1`, optionally the explicit `native-wire-v1`
dialect and matching bitstream ID. Older native clients remain compatible.
Record ANNOUNCE declares feature bit `pyrowaveFeatures:1`, or the documented
`pyrowaveAdaptiveFec:0/1` capability, without claiming native version 1.
Pyrolight, when it selects record framing for a record-only host,
also sends `x-ss-pyrowave.dialect:record-framed` and the bitstream ID. Nonary release/6.1.0-vrr18 predates those explicit echoes and is
recognized by its record capability markers, as is Nightjar, which sends
feature bit 1 to hosts that report PyroWave fields in `/serverinfo` and ignores
its additional pacing hints. User-agent strings are irrelevant.

Either dialect may echo `x-ss-pyrowave.fecBlocks:16` to receive frames in up to
sixteen FEC blocks instead of four (see [FEC policy](PYROWAVE.md#fec-policy));
Pyrolight does when the host offers it. A client that does not echo it receives
GameStream's layout. The layout is chosen only from this echo, never inferred
from packets.

Either dialect may also answer `x-ss-pyrowave.linkMbps:<Mb/s>` with the speed of
its own wired Ethernet route to the host; Pyrolight does when the host offers
it and the route is wired, and sends nothing on Wi-Fi. Nightjar sends the same
speed unasked as `x-ss-video[0].pyrowaveLinkMbps`, and
`x-rl-video[0].clientWireless:1` on a wireless route, which keeps bitrate
pacing (see [transport pacing](PYROWAVE.md#transport-pacing-and-diagnostics)). The value bounds the
bitrate and FEC and enables link pacing (see
[transport pacing](PYROWAVE.md#transport-pacing-and-diagnostics)). A client that
sends nothing keeps bitrate pacing; a malformed or repeated value is rejected.

Unknown revisions, native versions other than 1, FEC block layouts other than
16, duplicate/empty attributes, and contradictory dialect markers are rejected
with RTSP 400 and a text reason. Conventional codec requests bypass PyroWave
dialect and FEC layout negotiation.

## Record compatibility boundary

Records use the same native encoder and packetizer. A CPU scan is performed
only in record mode to describe actual record starts and the critical coarse
prefix. Short-header bytes 6–7 carry its leading packet count, and NV extraFlags
bit `0x80` marks shards that actually begin records. Straddling records are valid;
the host introduces no padding or extra GPU copies. Metadata precedes existing
FEC generation and encryption. The configured native FEC policy is reused;
compatibility does not add parity on a healthy network. A frame too large for
any protected uniform layout keeps that policy's parity on its critical prefix
alone, in a block of its own, and sends the detail without parity (see
[FEC policy](PYROWAVE.md#fec-policy)).

The receiving compatibility adapter strips validated optional padding, excludes
lost records, and admits partial frames only with an intact critical prefix.
Zero-parity record frames can expire after 1 ms without new data, only after
their final data packet actually arrived. Missing tails await a successor;
duplicates do not prolong deadlines. Native wire-v1 never uses this mechanism.
The native decoder clears absent coefficients and receives the compacted frame.
No legacy length-prefixed transport is implemented or inferred.

## Color capability translation

| Profile | Upstream HTTP bit | Pyrolight up to 6.2.15 | Legacy native / record HTTP requirement |
| --- | --- | --- | --- |
| SDR 8-bit 420 | `0x08000000` | `0x10000000` | `0x00800000` |
| SDR 8-bit 444 | `0x10000000` | `0x20000000` | `0x01000000` |
| HDR10 10-bit 420 | `0x20000000` | 420 plus `0x40000000` | 420 plus `0x02000000` |
| HDR10 10-bit 444 | `0x40000000` | 444 plus `0x40000000` | 444 plus `0x02000000` (native) or `0x04000000` (record) |

Pyroshine always advertises the legacy column. It adds upstream's bits only
when Pyrolight up to 6.2.15, reading them by its own column, sees either
exactly the probed profiles or nothing (see
[capability bits](PYROWAVE.md#capability-and-negotiation-extension)). It adds
the HDR444 record alias only when native HDR444 is supported.
Internal formats remain typed independent axes. Only 8-bit SDR and 10-bit
HDR10 are supported by the current scaled encoder, in full or limited range as
the client asks; contradictory depth or chroma requests are rejected. SDR uses
BT.709/sRGB; HDR uses BT.2020/PQ.

An HDR10 stream follows its content per frame, as the conventional codecs do,
only for a record client that presents by the control stream's HDR mode:
Nightjar, after the Rubylight host, which converts the planes by that mode,
not by the sequence header. Pyroshine recognizes it by its record ANNOUNCE:
feature bit 1 with neither an explicit `x-ss-pyrowave.dialect` echo nor the
Nonary adaptive FEC/bitrate attributes. For it, SDR frames are encoded as
10-bit SDR (sRGB transfer, BT.709 primaries and matrix) with HDR mode off, and
HDR frames as BT.2020/PQ with it on. Every frame's sequence header states its
own encoding. HDR mode travels on the control stream, separately from the
video, so a frame or two around a switch can be converted with the previous
mode; nothing in the record contract orders the two.

Every other HDR10 PyroWave stream keeps every frame in HDR10, SDR frames
mapped with their white at the 203-nit BT.2408 reference white (the same scale
as composition and the conventional converter): native wire-v1, because
Pyrolight reads the sequence header, and the other record clients, because
they normalize zero header color bits to the negotiated format.

Nonary's scaled encoder leaves sequence-header color bits at zero, including
HDR. Record sessions in Pyrolight therefore normalize default metadata from
negotiated SDP before native validation. Already matching metadata is
accepted; conflicting metadata is rejected. Native metadata is never
rewritten. Zero color bits mean BT.709/sRGB in a Pyroshine sequence header, so
a client that normalizes them must not be sent SDR frames in an HDR10 stream,
which is why only Nightjar's form receives them.

## Authenticated calibration

This section describes the HTTPS download probe that PyroWave clients use when
the host lacks UDP calibration. Current Pyroshine hosts also offer frame-shaped
[UDP bandwidth calibration](BANDWIDTH_CALIBRATION.md) for every codec, which
measures loss, bursts and queueing that a TCP download cannot.

Paired HTTPS `/serverinfo` advertises `PyroWaveBandwidthProbeBytes=33554432` and
`PyroWaveHostLinkMbps`. HTTP and unpaired clients do not receive probe discovery.
`GET /pyrowave-bandwidth-probe` checks the normal paired certificate fingerprint,
returns 32 MiB of fixed `0x50` bytes, and uses a reusable 64 KiB chunk. No client
address is accepted as a reflection target. Responses use no-store and a fixed
Content-Length. One probe may be active globally; another receives 429. A session
present at admission receives 409; unsupported hosts return 404. The response
holds its admission permit until completion/drop and stops producing chunks
after 15 seconds. Normal TLS/connection lifetime controls still apply when a
peer stops reading; this is not an independent socket deadline.

Routed physical, active, full-duplex Ethernet speed is determined from the
route's source interface and Linux sysfs; bridges, VPNs, loopback, Wi-Fi, and
unreadable speeds remain 0/unknown. Never use the fastest installed adapter.

The client runs an explicit warm-up and three measured pinned HTTPS downloads,
uses the slowest result and lowest known physical host/client capacity, and
reserves 20%. Decimal Kbps calculations use checked/wide integer arithmetic.
941 Mbps measured on 1 GbE yields 752.8 Mbps; 1000 Mbps yields 800 Mbps. There is
no 400/500 Mbps cap. This calibrates network throughput, not GPU/decode capacity
or a guarantee of loss-free UDP. Applying a recommendation is a user action.

## Validation limits

Record-framed shards were reassembled byte-exact by Nightjar's own record
reassembler (`rubylight-protocol`), with and without FEC.

Setup fixtures, packet/FEC/encryption tests, native byte-preservation tests,
reconnect dialect changes, and real loopback HTTPS authentication/admission tests
are automated. Bidirectional GPU codec tests compare all four profiles against
self-decode; the runner in the authoritative codec repository also tests 1080p,
1440p and 4K budgets at 50–800 Mbps and 60/120 FPS. Equal decoded samples establish
block-format compatibility for those inputs, not live network/display validation.

Real clients must still exercise the [reconnect matrix](reconnect-validation.md)
and [GPU/display matrix](PYROWAVE.md#validation-matrix), including loss, reordering,
HDR luminance and sustained gigabit traffic. Do not mark cross-fork streaming as
runtime-validated merely because codec fixtures and protocol tests pass.
