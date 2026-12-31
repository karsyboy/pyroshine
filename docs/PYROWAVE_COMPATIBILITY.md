# PyroWave compatibility and bandwidth probe

Pyroshine sends PyroWave *record-framed*, the transport dialect of Nightjar and
other Nonary-derived clients: the frame fills the GameStream shards back to
back, shards that begin a record are flagged, and the first shard names the
packets of the critical prefix, so a client decodes a frame that lost detail
packets. This guide also covers the authenticated bandwidth probe clients use to
estimate throughput.

## Setup negotiation

PyroWave is `bitStreamFormat` `3` (see
[capability bits](PYROWAVE.md#capability-and-negotiation-extension)). DESCRIBE
adds these attributes:

```sdp
a=rtpmap:99 PYROWAVE/90000
a=x-ss-pyrowave.bitstream:186f0393
a=x-ss-pyrowave.profiles:420-sdr8 420-hdr10 444-sdr8 444-hdr10
```

Nightjar offers PyroWave when it finds the rtpmap and the bitstream line. The
profile list contains only modes enabled by startup capability checks. The
bitstream ID names a verified block-format family, independently of C API ABI
or repository revision.

A record client's ANNOUNCE declares feature bit 1
(`x-ss-video[0].pyrowaveFeatures:1`). Nonary's `pyrowaveAdaptiveFec` attribute
does not stand in for it; it only selects the
[colors of SDR frames](#color-capability-translation). Nightjar also sends its
wired link speed unasked as `x-ss-video[0].pyrowaveLinkMbps`, and
`x-rl-video[0].clientWireless:1` on a wireless route, which keeps bitrate
pacing (see [transport pacing](PYROWAVE.md#transport-pacing-and-diagnostics)).
An invalid or repeated link speed is ignored. User-agent strings are
irrelevant.

An ANNOUNCE without record markers (such as a native wire v1 client's
`x-ss-pyrowave.version:1` alone), an unknown bitstream ID, and duplicate, empty
or malformed markers are rejected with RTSP 400 and a text reason. Conventional
codec requests bypass PyroWave negotiation.

## Record compatibility boundary

Records use the same encoder and packetizer as every other codec. A CPU scan
describes the actual record starts and the critical coarse prefix.
Short-header bytes 6–7 carry its leading packet count, and NV extraFlags bit
`0x80` marks shards that actually begin records. Straddling records are valid;
the host introduces no padding or extra GPU copies. Metadata precedes existing
FEC generation and encryption. The configured FEC policy is used unchanged;
compatibility does not add parity on a healthy network. A frame too large for
any protected uniform layout keeps that policy's parity on its critical prefix
alone, in a block of its own, and sends the detail without parity (see
[FEC policy](PYROWAVE.md#fec-policy)).

The receiving client admits partial frames only with an intact critical
prefix. Nightjar replays lost detail records from earlier frames of the same
format. No legacy length-prefixed transport is implemented or inferred.

## Color capability translation

| Profile | HTTP bit |
| --- | --- |
| SDR 8-bit 420 | `0x00800000` |
| SDR 8-bit 444 | `0x01000000` |
| HDR10 10-bit 420 | 420 plus `0x02000000` |
| HDR10 10-bit 444 | 444 plus `0x02000000` and `0x04000000` |

Internal formats remain typed independent axes. Only 8-bit SDR and 10-bit
HDR10 are supported by the current scaled encoder, in full or limited range as
the client asks; contradictory depth or chroma requests are rejected. SDR uses
BT.709/sRGB; HDR uses BT.2020/PQ.

An HDR10 stream follows its content per frame, as the conventional codecs do,
for a record client that presents by the control stream's HDR mode: Nightjar,
after the Rubylight host, which converts the planes by that mode, not by the
sequence header. Pyroshine recognizes it by its record ANNOUNCE: feature bit 1
without the Nonary adaptive FEC/bitrate attributes. For it, SDR frames are
encoded as 10-bit SDR (sRGB transfer, BT.709 primaries and matrix) with HDR
mode off, and HDR frames as BT.2020/PQ with it on. Every frame's sequence
header states its own encoding. HDR mode travels on the control stream,
separately from the video, so a frame or two around a switch can be converted
with the previous mode; nothing in the record contract orders the two.

Nonary builds with the adaptive attributes keep every frame of an HDR10 stream
in HDR10, SDR frames mapped with their white at the 203-nit BT.2408 reference
white (the same scale as composition and the conventional converter): they
normalize zero header color bits to the negotiated format, and zero color bits
mean BT.709/sRGB in a Pyroshine sequence header.

## Authenticated bandwidth probe

This section describes the HTTPS download probe that PyroWave clients use to
estimate the network's throughput (Nightjar's PyroWave bandwidth probe).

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
or a guarantee of loss-free UDP; the [network test](CLIENT_INTEGRATION.md#network-test)
sends UDP packets. Applying a recommendation is a user action.

## Validation limits

Record-framed shards were reassembled byte-exact by Nightjar's own record
reassembler (`rubylight-protocol`), with and without FEC.

Setup fixtures, packet/FEC/encryption tests, critical-prefix layout tests,
reconnect dialect changes, and real loopback HTTPS authentication/admission tests
are automated. Bidirectional GPU codec tests compare all four profiles against
self-decode; the runner in the authoritative codec repository also tests 1080p,
1440p and 4K budgets at 50–800 Mbps and 60/120 FPS. Equal decoded samples establish
block-format compatibility for those inputs, not live network/display validation.

Real clients must still exercise the [reconnect matrix](reconnect-validation.md)
and [GPU/display matrix](PYROWAVE.md#validation-matrix), including loss, reordering,
HDR luminance and sustained gigabit traffic. Do not mark client streaming as
runtime-validated merely because codec fixtures and protocol tests pass.
