# PyroWave architecture

Pyroshine treats codec, chroma sampling, bit depth, transfer function, color
primaries, matrix, range, and HDR state as independent negotiated properties.
The conventional H.264, HEVC, and AV1 paths continue to use Pixelforge and
Vulkan Video; PyroWave is a separate codec backend and never impersonates one
of those codecs.

For system/session ownership see [ARCHITECTURE.md](ARCHITECTURE.md); for capture
admission see [the pipeline guide](PIPELINE_OPTIMIZATION.md). The
implementation is under `moonshine-core/src/`:

| Concern | Code |
| --- | --- |
| C API, device and encoder handles, per-frame encode | `session/stream/video/pyrowave.rs`, `pyrowave/` |
| Encoder epoch and packet consumer | `session/stream/video/pipeline/pyrowave.rs`, `pipeline/pyrowave/consumer.rs` |
| Formats and wire dialects | `session/stream/video/{format,pyrowave_protocol}.rs` |
| Packetization, FEC, pacing, link budget | `session/stream/video/transport/` (`packetizer/pyrowave.rs` for the PyroWave layouts) |
| Negotiation | `rtsp/announce.rs` |
| Advertised profiles | `healthcheck/{codecs,encoders}.rs` |

## Pinned dependency

PyroWave is vendored like Pixelforge ([vendor guide](../vendor/README.md)):
`vendor/pyrowave/` is generated from an upstream commit plus the numbered patch
series in `vendor/pyrowave-patches/`, and is never edited by hand.

- upstream: `https://github.com/Themaister/pyrowave`
- base: `vendor/pyrowave-patches/UPSTREAM` (`a32b05e03d70826b19d4d11ff74fe166ed74371b`)
- C API: 1.1.1 (upstream 1.0 plus the series' additions)
- Granite: `53090429539bf3404250d18fe58db971f0907c04`
- Volk: `47cddf7ed97b94118a08aacb548a411188e016cc`
- Vulkan-Headers: `6802bb4733b63ed5efd3adb308a6c885ef180ea1`

The series holds everything Pyroshine needs beyond upstream: coefficient
packet validation in the decoder, the 4:4:4 payload size, the C API 1.1
additions (sequence-header color metadata, overlay layers for late
composition, and the completion contract below), their tests, and four
Granite scaler patches in `vendor/pyrowave/patches/` (SDR normalization,
two-layer 1:1 overlays, the BT.2408 203-nit reference white, and the Foundation
output transfers). The embedded scaler shaders are generated from the patched
scaler. What each patch does and
which can be offered upstream is in
[`vendor/pyrowave/LOCAL_CHANGES.md`](../vendor/pyrowave/LOCAL_CHANGES.md).

Nix builds the tree in `nix/pyrowave.nix`, applying the Granite patches to its
own Granite copy. CI and release packaging use `scripts/build-pyrowave.sh`,
which copies the tree, runs its `checkout_granite.sh` (clone at the pin, then
the Granite patches), verifies every transitive revision and runs packet
validation. `scripts/vendor-pyrowave.sh --check` verifies the tree against the
base and patches, that the generated shader headers belong to the shaders
([generated files](../vendor/README.md#generated-files)), and that `SOURCE_REVISION` in `pyrowave.rs` and Nix's
`upstreamRevision` name the same base; a unit test checks the same pins.

To update the base or a patch, follow the [vendor guide](../vendor/README.md#updating),
then run the full test suite and the manual GPU matrix below. Nightjar pins
its own PyroWave decoder (`protocol/desktop-media/pyrowave-sdk.pin` in its
repository): a change that reaches the bitstream must stay decodable by it.

At runtime Pyroshine first loads `lib/libpyrowave-shared.so.1` beside its
executable's directory (`/opt/pyroshine/lib` for the portable install,
`/usr/lib` for packages) when that file exists, then searches the loader paths
for `libpyrowave-shared.so.1` and `libpyrowave-shared.so`. Administrators and
developers may set `MOONSHINE_PYROWAVE_LIBRARY` to one explicit library path
for packaging tests or diagnostics. When set, no fallback path is attempted.
The accepted C API revisions are 1.1.1 and 1.1.0, so an unpatched upstream
build is rejected. Foundation BT.709 and either dialect's HLG require 1.1.1.
Record SDR and PQ and Foundation PQ also work with 1.1.0. The library is loaded
again for each encoder, and Pyroshine 0.26 and older accept only 1.1.0: a server
that still runs when a package update replaces its library cannot start another
PyroWave stream until it is restarted.

## Capability and negotiation extension

The normal `ServerCodecModeSupport` bits retain their existing meanings.
PyroWave uses the bits Nightjar and the other record-framed clients read:

| Bit | Mode |
| ---: | --- |
| `0x00800000` | PyroWave 4:2:0 SDR |
| `0x01000000` | PyroWave 4:4:4 SDR |
| `0x02000000` | PyroWave HDR10, with either advertised chroma mode |
| `0x04000000` | PyroWave HDR10 4:4:4 (sent with HDR10 and 4:4:4) |

Upstream moonlight-common-c later gave `0x00800000` to MPEG-2, `0x02000000` to
H.263+ and `bitStreamFormat` `3` to MPEG-2. A client takes these bits as
PyroWave only when DESCRIBE also carries the `PYROWAVE/90000` rtpmap and
`x-ss-pyrowave.bitstream`; MPEG-2 and H.263+ need an `MPV`/`H263` rtpmap,
which Pyroshine never sends (`healthcheck::server_codec_mode_support`). A host with
every profile advertises `0x07800000` plus its conventional codec bits. Never
set bit 31: clients parse the value into a signed `int`.

The server advertises a chroma bit only after loading a supported C API, matching
PyroWave to the capture-verified Vulkan adapter, confirming external-memory
interoperability, and creating the corresponding SDR encoder. It advertises the
shared HDR bit only when every advertised chroma mode also passes its 10-bit
probe. Conventional codec bits are likewise set only after creating the exact
Pixelforge pixel-format/bit-depth profile.

PyroWave encoding requires a hardware Vulkan device. Software Vulkan devices
are rejected explicitly, and the selected GPU is logged when the encoder starts;
there is no CPU encoder or fallback to a conventional codec.

The DESCRIBE response advertises the `PYROWAVE/90000` rtpmap, the verified
`186f0393` block-format family (`x-ss-pyrowave.bitstream`) and only the
profiles that passed startup probes (`x-ss-pyrowave.profiles`). A client's
ANNOUNCE declares record framing by feature bit 1
(`x-ss-video[0].pyrowaveFeatures`). An ANNOUNCE without it, an unknown
bitstream, and duplicate or malformed markers are rejected. See [compatibility](PYROWAVE_COMPATIBILITY.md).
Game Mode also serves the separate [Foundation PYRF](PYROWAVE_COMPATIBILITY.md#foundation-pyrf-for-moonlight-qt-v)
format for Qt V+ in full-range 4:2:0 BT.709 SDR, static PQ and static HLG.
Clients with the corresponding decoder and renderer support can also request
4:4:4 and limited range over PYRF.

Record-framed clients select the following ANNOUNCE SDP attributes:

| Attribute | Values |
| --- | --- |
| `x-nv-vqos[0].bitStreamFormat` | `0` H.264, `1` HEVC, `2` AV1, `3` PyroWave |
| `x-ss-video[0].chromaSamplingType` | `0` 4:2:0, `1` 4:4:4 |
| `x-nv-video[0].dynamicRangeMode` | `0` SDR, `1` HDR10 (also after `hdrMode=0`: PyroWave has no 10-bit SDR) |
| `x-nv-video[0].encoderCscMode` bit 0 | `0` limited, `1` full range. The colorspace in the bits above is not used: PyroWave's SDR is always BT.709 |
| `x-ss-video[0].pyrowaveFeatures` | bit 1: record framing |
| `x-ss-video[0].pyrowaveLinkMbps` | The client's wired Ethernet speed in Mb/s, sent unasked by Nightjar on a wired route of known speed. A value outside `1`–`1000000`, or a repeat, is ignored (see [transport pacing](#transport-pacing-and-diagnostics)) |
| `x-rl-video[0].clientWireless` | `1` (Nightjar): the client's route is wireless, so its link speed is not used. An empty or repeated attribute counts as wireless |

PyroWave uses an 8-bit intermediate for SDR and a 10-bit intermediate for HDR10.
An HDR10 stream to Nightjar encodes SDR content as 10-bit SDR (sRGB transfer,
BT.709 primaries and matrix) and reports HDR mode off for it (see
[color capability translation](PYROWAVE_COMPATIBILITY.md#color-capability-translation)).
The optional Pyroshine bit-depth attribute remains available to conventional
codecs, but contradictory or unsupported PyroWave combinations are rejected;
Pyroshine does not silently fall back to another chroma, depth, or codec.

PyroWave encodes the negotiated range: the scaled RGB API writes full or
narrow (limited) range YCbCr at the stream's bit depth and records it in the
sequence header. Moonlight clients such as Nightjar ask for limited range unless their full-range setting is on, and
convert the decoded planes with that setting rather than the header, so the
range is never substituted. Range needs no startup probe of its own; profiles
are advertised by chroma and dynamic range only.

PyroWave has floating-point decoded samples rather than a coded 8/10-bit
profile. Pyroshine's bit-depth selection controls the scaler's R8 or R16
intermediate planes; HDR10 always uses the R16 path with BT.2020/PQ metadata.

## Auto HDR in Game Mode

Auto HDR can expand eligible SDR in PQ on both Record Framed and Foundation
streams. Both dialects support static HLG expansion in Explicit SDR mode
when the client offers HLG for that dialect.
Both use the negotiated 4:2:0 or 4:4:4 chroma and limited or full range.
The profile, transfer and framing must already be supported by the client and
the host's PyroWave probe. See [eligibility and tuning](NATIVE_PRESENTATION.md#auto-hdr-eligibility).

The Vulkan prepass applies ITM or NVIDIA TrueHDR and composites separable
layers at SDR white. It exports a single FP16 RGB image in BT.2020/PQ
on the capture GPU. PyroWave samples it in place, converts to the negotiated
transfer and quantizes the YCbCr planes. The converter and encoder transfer
ownership through explicit Vulkan image barriers. The converter waits before
submitting the encode, and PyroWave's completion fence permits the next
conversion to reuse the image. A failed setup leaves the negotiated base
available. An uncertain GPU completion retains the resources in use.

On a PQ session, record clients that follow HDR mode receive SDR for an
ordinary SDR scene and PQ for expanded or native HDR. Static HLG keeps HLG
across scene changes. Pyroshine advertises record HLG with bit 128 in
`HdrFormats` and `x-rl-video.hdrFormats`. A record client selects HLG with
`x-rl-video[0].hdrFormat:2` alongside `dynamicRangeMode:1`. Record HLG uses
the original sequence code 0, with the transfer supplied by SDP. Foundation
uses sequence code 1 and its own capability flags.
Synthetic PQ mastering data travels on the HDR mode control path. PyroWave
uses static HDR metadata. The prepass uses the pinned encoder ABI and
the existing client bitstream.

## Bitrate and bandwidth

Pyroshine passes the client's requested bitrate to conventional encoders. For
PyroWave, whose current API exposes a per-frame maximum rather than a CBR
target, Pyroshine derives that maximum in bytes from `bitrate / (frame_rate * 8)`, aligned
down to a 32-bit word exactly as clients do. Valid budgets range from
1 KiB to just under 3 MiB. The value is logged when the encoder starts. There
is no separate low bitrate cap for 4:4:4 or HDR.

Client default-bitrate heuristics are owned by the client (Nightjar's
automatic bitrate), not a host congestion controller. The negotiated manual bitrate remains authoritative;
FEC feedback adjusts parity, not PyroWave codec bitrate. A client may change
the bitrate of its own stream with `GET /bitrate`
([client integration](CLIENT_INTEGRATION.md#live-bitrate)): the next frame is
encoded with the budget derived from the new rate by the same rule, and the
sender paces frames at it from that frame on. A reconnect restores the rate its
ANNOUNCE negotiates. Pyroshine itself runs no bitrate controller.

The one bound the host applies is the network link. When the route to the
client leaves through a physical, full-duplex Ethernet interface, or the client
reports its wired speed (`x-ss-video[0].pyrowaveLinkMbps`), ANNOUNCE lowers a PyroWave
bitrate the slower of those links cannot carry to the most it can: 93% of the
link speed, minus IP/UDP headers and Ethernet framing, sent within nine tenths
of each frame interval (the rest absorbs a late encode instead of delaying every
later frame), at the least FEC the stream can use (`fec_percentage` when fixed, `fec_min_percentage` when
automatic), and logs the change. A live `/bitrate` change is bounded the same
way. On 2.5 GbE with 1392-byte packets that is about 1.97 Gb/s at no parity
and 1.65 Gb/s at 20%. Without the bound, frames the link cannot serialize queue
in front of the NIC, where the qdisc drops whole GSO super-packets after
`sendmsg` succeeded: dozens of consecutive shards per FEC block, which no
parity recovers. Wi-Fi, bridges and VPNs report no speed and bound nothing
(`link_budget.rs`).

Actual throughput depends on content and format. Measure encoded payload, UDP
bytes (including FEC/protocol/encryption) and estimated Ethernet bytes separately;
see [benchmarking](BENCHMARKING.md#gpu-cost-and-admission-diagnostics). Resolution
or the requested bitrate alone does not establish physical-link headroom.

## Transport pacing and diagnostics

PyroWave produces a complete intra frame at once, and the client decodes it only
once its last datagram arrived, so the time a frame's send takes is latency.
Pyroshine retains UDP GSO, but spaces GSO super-packets across the frame's
transmit window instead of submitting every chunk back-to-back.

The window depends on `[stream.video] pyrowave_pacing`. Bitrate pacing spreads
each frame across the time its encoded size represents at the stream bitrate:
safe for any path, but below the link's capacity it costs most of a frame
interval (about 5–6 ms at 500 Mb/s and 120 FPS on 2.5 GbE). Link pacing sends a
frame at 80% of the slower known wired link instead, and never slower than the
bitrate window; at 500 Mb/s on 2.5 GbE that is about 1.4 ms. The 80% leaves the
switch ports a frame crosses room for other traffic. In the default `auto`
mode, link pacing needs both ends' speeds: the host's own route
(`link_budget.rs`) and the client's `x-ss-video[0].pyrowaveLinkMbps`, which
Nightjar sends only for a wired route. A client that reports
`x-rl-video[0].clientWireless:1`, and a Wi-Fi, VPN or other client, keeps bitrate
pacing, because an access point or slower hop downstream would drop or queue
the burst. `link` also uses link pacing when only one end is known; `bitrate`
never does. ANNOUNCE logs the resolved mode and burst rate.

A client can also measure the pace at which whole frames reach it
([network test](CLIENT_INTEGRATION.md#network-test)) and send it as
`x-ss-video[0].pyrowavePaceMbps`. In the `auto` and `link` modes it then replaces the
80% share, on any kind of network, until the client moves to another one.
A frame then does not go faster than that pace to make up for its encode time either:
the network would drop what is beyond it. Only a pace too low for the stream, as one
measured for a much lower bitrate, gives way to what sends a frame within nine tenths of
its frame interval.

### A slower hop on the way

A port, switch or adapter between two faster ends, whose speed neither end reports, drops what its
buffer cannot hold of a frame. So does a measured pace once the frames are larger than those it was
measured with. While frames are sent faster than their bitrate window, `transport/loss_pace.rs`
therefore reads the client's FEC reports (`SS_FRAME_FEC_STATUS`):

1. A FEC block counts, repaired or not, if it misses at least eight packets, and at least a tenth of
   those from the first missing one on. Three such frames within two seconds start a trial.
2. From the first missing packet of a block on, the buffer in front of the hop is full, and what
   arrives of the rest is what the hop passes on. That share times the frame's pace is the hop's
   speed, whatever its buffer or the bitrate. The trial's pace is nine tenths of it. If frames are
   still lost, it is lowered up to three times.
3. The pace stays only if it loses fewer frames, as for the
   [other codecs](PIPELINE_OPTIMIZATION.md#encoding-caches-and-queue-selection), and like a measured pace it
   also limits late frames and gives way when it is too low for the stream.
4. The answer holds for 30 seconds, and up to ten minutes when the loss comes back. Then the first
   frame that loses packets brings the pace back.

Random loss seldom takes as many packets so close together, so it does not slow the stream; parity
repairs it. Loss in runs of packets does start trials, which last a few seconds each and become rare
when they do not help. Loss that hits only parity is not reported, and harms no picture.
Frames spread across their bitrate window (`bitrate`, or an unknown link without a measured pace)
already take as long as they may, and are not slowed. A client that connects, resumes or moves to
another address starts at the usual pace.

### The schedule of a frame

Within that window, the sender's schedule is the same in both modes. The schedule is anchored to the
capture timestamp, so GPU encode time consumes part of the window rather than
being added to it. The sender distributes chunks across the remaining time
without reordering or interleaving frames, and never faster than four times
the bitrate, nor faster than the usable share of the host's link. If the whole window elapsed during encode or while the frame waited
behind the previous one, the frame is spread across the time left before the
next capture slot (nine tenths of the frame interval after capture), never
slower than the bitrate window. Restarting a full window there would add it to
the delay and make every following frame wait behind it, for example while the
GPU stays at idle clocks or a game contends for its queue. If socket
backpressure consumes scheduled slots, the sender moves the rest of the frame
back by the wait instead of emitting an unbounded catch-up burst. The rest keeps
the pace that the frame had, also when a late frame goes faster than the bitrate:
a wait means that the send buffer is full, and that buffer already holds the
frame to the speed of this PC's link without losing packets. A slower rest
measured 2 to 3 ms later at the 95th percentile on a 2.5 Gb/s link whose speed the
host does not know. It lost fewer packets only when a slower port with less than
about 512 KB of buffer followed a full link. A frame the link
cannot carry within its slot takes the link's time and delays the next one,
rather than overflowing the host's transmit queue.

A GSO send carries at most 16 datagrams. The qdisc holds each send as one
skb, and an AQM qdisc such as `fq_codel` drops whole skbs: a full 64 KiB send
(47 datagrams at 1392-byte shards) is a quarter of a 190-shard FEC block, more
than the 25% parity maximum repairs, while 16 stay within it twice over. A send of
[jumbo packets](CLIENT_INTEGRATION.md#jumbo-packets) holds no more bytes than that, which is
two of the largest.

Those drops happen after `sendmsg` succeeded and reach no socket or UDP
counter (`UdpSndbufErrors` counts send-buffer waits the sender retries). The
sender reads the drop counter of the root qdisc on the interface that routes to
the client over rtnetlink every five seconds, and warns at most once a minute
when it grew during a stream. The counter covers all of the interface's traffic.
A queue replaced during a stream counts from zero, and a failed reading is repeated
at the next interval.
[Tips](TIPS.md#stop-high-pyrowave-bitrates-from-losing-frames-on-the-host)
covers the `fq` qdisc, which does not drop a single flow for queueing delay.

The encode thread does not wait for a frame's paced send: it captures and
encodes the next frame meanwhile, within two frames admitted and not yet sent,
so a full-budget frame whose send ends just after the next refresh tick no
longer costs that capture. A slow link withholds capture demand at that bound
rather than queueing encoded frames. See [capture admission](PIPELINE_OPTIMIZATION.md#capture-admission-and-presentation).

Packet size and GSO limits are derived from negotiated shard layout, not a fixed
number of submissions per frame. `stream.video.max_packet_size` can cap client
requests for an MTU-constrained path; its on-wire meaning is documented in the
[configuration reference](CONFIGURATION.md#streamvideo).

Trace logging emits one `Video frame transport` event per frame with encoded
and wire bytes, data/parity shard counts, FEC blocks, GSO chunks, final partial
chunk size, `WouldBlock`/fallback counts, pacing lateness, send duration, and
effective wire bitrate. For a diagnostic A/B test only, setting
`MOONSHINE_VIDEO_DISABLE_GSO=1` sends individual shards while retaining the
same frame-aware pacing cadence, in the same groups of up to 16. So does a host
without UDP GSO. This is intentionally not a configuration
setting or a recommended production mode.

## FEC policy

Video FEC is configured under `[stream.video]`:

```toml
fec_mode = "auto"       # off, fixed, or auto
fec_percentage = 20     # fixed percentage or auto starting point
fec_min_percentage = 0
fec_max_percentage = 25
```

The default mode is `fixed`, preserving existing configurations that only set
`fec_percentage`. `off` emits exactly zero parity and overrides Moonlight's
minimum-parity request. `fixed` retains that minimum for small frames. `auto`
consumes Moonlight's existing Sunshine `SS_FRAME_FEC_STATUS` feedback. A block
the client could not recover raises protection as soon as its report arrives,
to the share of the block's data that was lost plus half again, and by a
further step (5 points for PyroWave, 4 otherwise) when that frame already
carried the current level; frames sent before a raise report the older level
and do not raise it again. Recovered loss adds one or two points at the end of
a sample window. Moonlight reports only frames that lost packets, so a sample
window ends after 120 reports or one second, whichever comes first, and a
second without reports is a clean window. After any loss, protection holds
for 5 seconds (PyroWave) or 10 seconds (other codecs) before clean windows
lower it: PyroWave sheds a quarter of its protection above the minimum every
clean window, because every frame is independently decodable, and other codecs
lose one point per five clean windows. Because the first unrecoverable block
raises protection before the next frame, `fec_percentage = 0` is a practical
starting point for PyroWave; each point of parity lengthens every frame's send
by that share. A resumed client starts again from `fec_percentage`. Changes
are clamped to the configured range and take effect at the next frame
boundary.

Automatic parity stays inside the stream's bitrate, for every codec: the
encoder's bitrate shrinks by the parity's share (the bitrate × 100 /
(100 + parity)), so video plus parity stay at the bitrate the client asked
for. PyroWave resizes its frame budget; Vulkan Video, VA-API and NVENC change
their CBR target from the next frame without a keyframe, as a live bitrate
request does. Parity added on top would load a link that may already be full, causing
the loss it is meant to repair. The budget follows a parity raise at once,
holds for 10 seconds after the last raise and then recovers 2 points per
second, so the picture keeps one quality through a lossy stretch instead of
changing with every parity step. A clean link keeps automatic parity, and so
the budget, at zero; wired streams encode at the full bitrate. The bitrate
reported to the client, and the one PyroWave frames are paced at, stay the
stream's. Fixed parity (`fec_mode = "fixed"`) still adds parity on top of the
bitrate. Packet headers are not part of the budget. On a known Ethernet link, automatic PyroWave parity is
also capped at the headroom the link leaves beside the video bitrate (never
below `fec_min_percentage`): parity the link cannot carry is dropped together
with the data it protects. A stream at the link's full bitrate therefore runs
at the minimum parity.

A browser stream has parity of its own, in the same share, and reports no
losses. For it, `auto` is the clamped starting percentage as a fixed share,
with every codec (`FecChoice::Unreported`): it comes off the bitrate at the
start, and the encoder does not budget for it again. A native client that takes
the session over gets automatic parity again.

A client can choose the error correction of its own stream, except with PyroWave
([Error correction chosen by the client](CLIENT_INTEGRATION.md#error-correction-chosen-by-the-client)).

Large frames must fit representable Reed-Solomon blocks: at most 255 shards
each, at most four blocks per frame in GameStream's header. At 1392-byte packets
that keeps 20% parity only up to 848 data shards, about 1.1 Gb/s at 120 FPS; a
full 1.3 Gb/s frame (985 data shards) fits only 3%, and above about 1.4 Gb/s no
protected four-block layout exists.

If requested protection does not fit four blocks, choose the largest
lower integer percentage Moonlight can recover exactly; use zero only when no
protected layout is representable. Such frames are logged (rate-limited) with
the requested and effective percentage, and the pipeline summary reports the
effective parity percentage and the number of frames that carried less than
requested.

A record-framed frame with no protected uniform layout keeps parity on its
critical prefix instead, the layout Nightjar, Vibepollo and Rubylight use:

- **Block 0** holds exactly the prefix's shards (the sequence header and the
  coarse-band records, whose count the first shard carries) with the highest
  representable parity at or below the requested percentage.
- **Up to three detail blocks** of at most 1023 data shards follow, without
  parity. When four uniform blocks cannot carry even 1%, three detail blocks
  cannot carry any parity either.

These clients decode a frame whose prefix arrived even with detail packets
missing, so a lost detail packet costs detail instead of the frame. At
1392-byte packets this applies from about 1,020 data shards per frame: 560 Mb/s
at 60 FPS loses 20% uniform parity, and 670 Mb/s any. The prefix is found from
PyroWave's per-block metadata, which is indexed by block number, before the
frame is planned. A frame whose records disagree with that prefix is refused.
The log line names the prefix's data and parity shards, and the pipeline
summary counts such frames as reduced.

Sender parity uses the same rule as Moonlight's receiver:
`ceil(data_shards * fec_percentage / 100)`. The emitted integer percentage is
chosen first, so metadata always reconstructs the exact parity count. FEC is
computed over the complete plaintext shard and each transmitted shard is then
encrypted independently; changing that ordering would break recovery.

## Visible dimensions and scaling

The negotiated/compositor, bitstream, decoder output, and libplacebo crop all
use the true visible dimensions. PyroWave alone aligns its wavelet storage to
32 pixels internally (for example, 3840x2160 uses an internal height of 2176).
Moonlight allocates visible-sized output planes, so padded rows or columns are
never presented or fractionally rescaled. At matching source and stream sizes,
the GPU path preserves 1:1 texels. A differing compositor extent uses the
existing PyroWave GPU scaler with its quality path; it does not introduce CPU
readback or a software conversion.

## GPU path and ownership

The production data path is:

```text
application -> Pyroshine compositor GBM image -> DMA-BUF fd
            -> PyroWave-owned Vulkan device on the same physical GPU
            -> imported VkImage in GENERAL layout -> GPU scaler/color transform
            -> GPU wavelet encode -> persistently mapped encoded bitstream
```

Late-composition layers (a Steam notification, then the cursor; see
[late composition](COMPOSITOR.md#late-composition-cursor-and-steam-notifications))
travel with the frame and are passed to
`pyrowave_encoder_encode_gpu_scaled_layers`: CPU texels are uploaded
only when their generation changes; DMA-BUF layers are imported for the one
encode, like frame sources, and read in place. Both are blended 1:1
with their opacity before color conversion.

There is no CPU framebuffer readback or CPU RGB/YUV conversion. The encoder
reads the compressed bitstream back into a persistently mapped host buffer,
and the packetizer copies it once from there into the pooled network shards
(`pyrowave_encoder_get_mapped_raw_bitstream`). Pyroshine writes the sequence
header and block packets itself, in the layout `pyrowave_encoder_packetize`
produces. Images are
[imported for each frame, not cached](PIPELINE_OPTIMIZATION.md#encoding-caches-and-queue-selection).
A DMA-BUF whose planes are in different buffers is refused: `kcmp(2)` compares
the planes' file descriptors, or their inode numbers where it is unavailable.
File descriptors are duplicated because the C API takes ownership. The compositor
buffer is released only after PyroWave's
packetization call has waited for the GPU encode.

Failures keep the same rule ([encoder failure contract](ARCHITECTURE.md#video-path)).
The vendored library documents a completion contract in `pyrowave.h`: a
scaled encode records the scaler and the wavelet encode in one command buffer
and submits it once, so a failed encode has queued no reads of the source, and
the readback calls (`compute_num_packets`, `packetize`) check their fence wait
instead of trusting Granite's unchecked `wait()`. Every failed frame can
therefore release its source, except `ERROR_GENERIC` from the encode or the
packet-count wait, which means completion of queued reads could not be
established: the source stays unreleased and the session ends. Missing
device/API support (`NO_VULKAN`, `NOT_IMPLEMENTED`) and a generic readback
error are terminal too; per-frame argument, external handle and memory
failures drop the frame. PyroWave frames are independent, so a dropped frame
needs no IDR. Re-check this classification when the pin changes.

Capture is receiver-driven: one credit covers encode through socket-send
completion, while GPU consumption releases the source independently. Epoch
changes invalidate queued/racing captures. The mapped readback buffer belongs
to the C encoder and is reused until the frame budget outgrows it. A replay
(static-scene resend after demand returns) packetizes the last completed frame
from that buffer again; any later submission, or a budget increase that may
reallocate the buffer, invalidates it. See
[the pipeline contract](PIPELINE_OPTIMIZATION.md). An import serves one encode
and is dropped once its fence has signaled; one whose completion is unknown is
kept until teardown. Keep the plane checks and child-before-parent cleanup
intact.

`pyrowave.rs` and `pyrowave/` own the PyroWave C API unsafe boundary. It loads a
narrow handwritten set of symbols (`pyrowave/ffi.rs`), validates the exact ABI, owns device/encoder/image handles, and
destroys child resources before the library/device can unload. Other Vulkan and
native unsafe boundaries exist elsewhere in Pyroshine.

## Transport extension

For Nightjar and other Nonary-derived clients, PyroWave frames travel
record-framed through the ordinary GameStream packetizer: the frame (sequence header and blocks, up to 3 MiB) fills the
shards back to back, shards that begin a record are flagged, and the first
shard names the packets of the critical prefix (see
[record compatibility](PYROWAVE_COMPATIBILITY.md#record-compatibility-boundary)).
There is no per-shard PyroWave length prefix or padding inside the encoded
frame. Existing sequencing, encryption, multi-block FEC, and frame boundaries
remain unchanged. Every PyroWave frame is independently decodable, so IDR
requests resend the last complete PyroWave frame and reference-frame
invalidation has no codec state to modify. Foundation uses the same encoder
and enclosing RTP transport, with a [separate packetizer](PYROWAVE_COMPATIBILITY.md#foundation-pyrf-for-moonlight-qt-v).

The web interface's browser stream can also carry PyroWave, when the user
chooses it. The browser asks for `pyrowave` (and `yuv444` for 4:4:4) in its
stream request; the host negotiates it like a Moonlight format, from the same
`pyrowave`, `pyrowave_444` and `pyrowave_hdr` capabilities, and refuses a
bitrate whose frames fall outside PyroWave's 1 KiB to 3 MiB. The PyroWave packet
consumer then hands each whole frame to the browser instead of
packetizing it; the browser's WebTransport framing and FEC carry it, and
`web/public/stream/pyrowave.js` (upstream Moonshine's WebGPU port of the
decoder shaders) reads the header's size, chroma, matrix, range, siting and
transfer. No dialect or pacing link is negotiated for a browser.

## Validation matrix

The automated suite covers format independence, capability masks,
range rejection, dependency provenance, DMA-BUF identity, color selection, and
large-frame transport layout. Hardware validation still must cover, on each
supported driver/GPU:

1. 1080p60 and 4K60/120 where supported.
2. 4:2:0 SDR and HDR10.
3. 4:4:4 SDR and HDR10.
4. Full- and limited-range metadata and SDR/HDR mode changes.
5. Packet loss, FEC recovery, and oversized keyframe delivery.
6. Long-running bitrate, latency, VRAM, and retained-import stability.
7. A decoder built from the same vendored tree.

`moonshine-bench` can exercise the format axes directly. Its
`--pyrowave-matrix` mode covers 1080p, 1440p, and 4K at 60/120/144 FPS for the
selected chroma/HDR configuration. For example:

```sh
moonshine-bench --codec pyrowave --chroma 444 --bit-depth 10 \
  --full-range --hdr --resolution 3840x2160 --fps 120 --bitrate 500000000 \
  --duration 30 -- your-test-application
```

Its report includes encoded frame-size percentiles, encoded and approximate
wire throughput, packets per frame, and separates compositor queueing, import,
conversion, submit, GPU/encode wait, packetization, send, and total server-side
latency. PyroWave's
GPU scaler is included in its submit/wait measurements; it does not use the
separate Pixelforge conversion stage.

For client diagnosis, a complete frame dropped before decode can indicate a busy
client frame mailbox, not server packet loss. Compare host transport evidence
with client decode/presentation statistics. V-Sync and refresh rate can limit
presentation; decoder initialization failures or device loss require compatibility
investigation. Use [reconnect checks](reconnect-validation.md) for mode changes.

Do not describe a mode as runtime-validated merely because its unit tests or
build passed. Record the host/client revisions, GPU/driver, modes and duration.
