# Native presentation and HDR

Applications present through their actual Wayland or XWayland surfaces. Smithay
owns mapping, stacking, focus, buffer transactions, frame callbacks and
presentation feedback. Pyroshine captures the visible compositor scene and
exports DMA-BUFs to the existing video pipeline. It does not install or activate
a Vulkan implicit layer, substitute application surfaces or intercept Vulkan
presentation.

```mermaid
flowchart LR
  App[Application / Wine / Proton] --> WL[Wayland surface]
  App --> X[XWayland surface]
  WL --> Scene[Pyroshine scene]
  X --> Scene
  Scene --> DMA[Direct or composed DMA-BUF]
  DMA --> Encoder[H.264 / HEVC / AV1 / PyroWave]
  Encoder --> Client[Moonlight client]
```

## Color ownership

Pyroshine advertises `wp_color_manager_v1` version 3 and
`wp_color_representation_manager_v1` version 1. Supported declarations include
parametric sRGB/BT.709, BT.2020 with ST 2084/PQ, extended linear sRGB, and the
standard Windows-scRGB and Windows-BT.2100 requests. The supported alpha
representation is premultiplied electrical RGB, identity coefficients and full
range. ICC profiles, arbitrary container primaries, arbitrary transfer powers,
HLG and straight-alpha representations are not advertised.

Descriptions are stored in Smithay's surface transaction cache. They latch
with the buffer, including synchronized subsurfaces and delayed transactions.
Unsetting a description, changing to SDR and destroying a surface clear its
HDR state. Output/preferred-description notifications follow negotiated HDR
changes on reconnect. Game Mode also publishes changed [HDR display limits](CLIENT_INTEGRATION.md#hdr-display-luminance) on reconnect.
A PQ output and its preferred surface description expose the target range
and frame-average target from the current authorization. Wayland carries the
minimum in 0.0001-nit units and the peak and average in whole nits. The PQ
encoding range and 203-nit reference white retain their normal values. A
description on a different or hidden window cannot
provide the captured surface's metadata.

### The client's display

In an HDR stream the preferred description is BT.2020/PQ. Its target luminance is
the whole PQ range, 0 to 10,000 nits, unless the client said
[how bright its display is](CLIENT_INTEGRATION.md#hdr-display-brightness): then it is
that display's black level and peak, with its peak as MaxCLL and its full-frame level
as MaxFALL. The primary luminance range and the 203-nit reference white stay as they
are. When the display changes, outputs send `image_description_changed` and surfaces
`preferred_changed` with an identity that was never used before; applications that
adapt ask again. SDR streams are not affected, and the range applies as soon as a
reconnect makes the stream HDR.

Only Wayland applications can ask, Wine's Wayland driver included where it does; X11
has no such question.

| Surface declaration | Direct exported frame | Encoder behavior |
| --- | --- | --- |
| None, sRGB or BT.709 SDR | `Srgb` | RGB/YUV conversion without a transfer change, signaled as sRGB (H.273 transfer 13) |
| Gamma 2.2 SDR | Not exported directly: composed | Composition decodes gamma 2.2 and writes sRGB |
| BT.2020 + PQ | `Bt2020Pq` | RGB/YUV conversion using BT.2020; no additional PQ OETF |
| Linear sRGB / Windows-scRGB | `ScrgbLinear` | BT.709 to BT.2020 matrix, 80 cd/m² per linear unit, then PQ |

SDR streams carry sRGB-encoded samples and say so: signaling the BT.709
transfer would make decoders apply BT.1886, which renders the same samples
darker than PyroWave, which also signals sRGB. Gamma 2.2 surfaces are composed
so direct and composed capture agree and every encoder, including PyroWave,
receives sRGB. The conventional converter can also re-encode gamma 2.2 and
BT.709-video (BT.1886) sources as sRGB; Desktop Mode uses that for PipeWire
producers such as Mutter that declare gamma 2.2.

The matrix of SDR pictures is BT.709, or BT.601 for a client that asks for it
(see [color range and SDR matrix](CLIENT_INTEGRATION.md#color-range-and-sdr-matrix)).
That choice changes the matrix and its code in the stream, never the transfer or
the primaries, and never an HDR picture.

Buffer precision never selects HDR. Undeclared 10-bit and FP16 buffers are SDR.
The native encoder supports the scRGB 80-nit unit; parametric descriptions with
a different linear scale fail as unsupported. Parametric SDR supports the
standard 80-nit range/reference white. PQ is absolute and uses the stream's
203-nit reference white; alternative viewing-condition adaptation is not
implemented. Unsupported combinations fail instead of being mislabeled.

Applications can supply mastering primaries, white point, mastering minimum and
maximum luminance, MaxCLL and MaxFALL through the standard parametric creator.
These remain associated with that surface and travel in `ExportedFrame` to the
existing encoder HDR SEI/OBU and Moonlight HDR control signaling. Conventional
encoders switch SDR/HDR descriptions per frame. PyroWave retains its negotiated
output color space and explicitly converts SDR sources to PQ in an HDR session,
with SDR white at the same 203-nit reference as composition; its control state
describes those encoded output pixels. Coordinate/luminance units are converted
to the existing HDR10 metadata representation.

Metadata keeps each group's presence (`HdrMetadata`): the mastering display is
known only when the client declared its luminance range (declared luminance
without primaries uses the description's primaries and D65), and MaxCLL/MaxFALL
are separate. Neither the protocol's implied primary luminance range nor
scRGB's 80-nit unit is reported as a mastering peak. At the wire
(`Hdr10Metadata::for_stream`), unknown content light levels are written as 0
(unknown) and an undeclared mastering display as the documented HDR10
compatibility values: BT.2020 primaries, D65 and 1000 nits. That fallback is a
rendering policy for clients that tone-map on these fields, not a statement
about the source; content light levels alone never change it.

An HDR picture whose application declares no metadata at all goes out with the
client's display instead, if that is known: its range as the mastering display, its
peak and full-frame level as MaxCLL and MaxFALL. The application was told to draw for
it, so the client need not tone-map again. Anything the application declares itself
is sent as declared and never filled up from the display.

Mastering metadata travels on key frames and decoders keep it until the next.
A metadata-only change (the PQ description is unchanged, so no header switch
forces an IDR) requests a key frame for the first frame of the new metadata,
at most once per second; a key frame that fails to encode is requested again
with the next frame. The control stream carries the same values.

### Composition and direct export

Direct capture uses the real topmost eligible compositor surface. Existing
opaque-region, surface-tree, scaling, transform, cropping, lifetime, DMA-BUF
import and scene checks still apply. SDR cursor/notification late composition
remains available. No CPU frame readback or new copy is used in production.

When the scene requires GLES composition, each texture uses its own committed
color declaration. Conversion occurs in the existing texture draw, with
programs compiled once at startup, without an additional GPU pass. An HDR
primary application produces a BT.2020/PQ composition; scRGB is converted once,
PQ textures retain their encoding, and SDR overlays are anchored to 203-nit
reference white. An SDR primary produces an SDR composition, as does every scene of
an SDR stream; HDR surfaces in it [roll their highlights
off](#hdr-applications-in-an-sdr-stream). The primary application's rendered surface tree supplies composition metadata,
including native Vulkan subsurfaces. Visibility and opaque coverage use the
same scaling and positioning as the draw. An opaque foreground that covers
the output prevents a hidden HDR application from supplying metadata. When
the target changes between SDR and HDR, each capture buffer is redrawn in
full before reuse because the color conversion changes even for undamaged pixels.

The conventional converter can blend supported SDR cursor and notification
layers over direct PQ at the SDR reference white. Other layers use
color-aware compositor composition. See [capture eligibility and Steam
scene behavior](COMPOSITOR.md).

## Auto HDR eligibility

Game Mode defaults to Automatic Auto HDR, which requires the compositor's
game identity. For a Lutris Wine entry, Pyroshine can also identify a native
Wayland game window when the configured Windows executable matches the
entry's title and the window's process runs that executable. A Lutris entry
that names a separate launcher as its executable gives no game identity
through this check. Explicit SDR permits a standalone primary application with
unknown game identity. The compositor excludes recognized Steam launcher
windows, ambiguous scenes with multiple base windows or a visible HDR
overlay, and native PQ or scRGB. Surface declarations determine color,
including SDR on an undeclared FP16 buffer. A separable SDR cursor or overlay
remains outside the candidate game layer.

The authenticated device can block expansion for its next launch or resume.
Automatic expansion supports negotiated 10-bit HEVC and AV1 PQ in native
4:2:0 or 4:4:4, in limited or full range, after the encoder profile passes
its probe. Nightjar packed PQ follows the probed 4:2:0 carrier profile.
Static HLG on HEVC or AV1 requires `explicit_sdr` and the separate HLG
probe. [PyroWave](PYROWAVE.md#auto-hdr-in-game-mode) supports PQ in both dialects
and static HLG with Explicit SDR and an HLG-capable client offer. Hardware validation of AV1
expansion is pending. An opaque,
unscaled DMA-BUF that represents the whole game can go directly to the
Vulkan input converter. When the game needs GLES composition, the converter
applies the same curve to its sRGB base. Supported cursors and Steam
notifications blend afterward at the configured SDR white, in PQ for
PQ output and in linear display light for HLG. Auto HDR
uses GLES for scaled games so sampling matches composite capture.

When a visible SDR layer cannot be separated from an otherwise eligible
game, the composed image uses the base's SDR white. PQ uses the configured
white and fallback HDR10 metadata. HLG uses its 203 cd/m² reference white
and keeps the same VUI. Native HDR takes precedence and follows the base's
native HDR conversion and metadata rules.
Interactive Steam overlays, popups and surfaces that require color-aware
composition follow the compositor's scene rules. An in-game HUD drawn in
the game buffer follows the game's curve. Debug target `moonshine_core::auto_hdr`
reports changes in source color, capture encoding, negotiated video and decision.
[Per-application settings](CONFIGURATION.md#auto-hdr-for-a-game-mode-application).

### Vulkan inverse tone mapping

The shader decodes sRGB and converts the linear RGB to BT.2020. A continuous
luminance curve maps input anchors `0`, `0.18`, `0.75` and `1` to black,
middle gray, SDR white and peak in cd/m². Within each interval it raises the
normalized input position to the contrast multiplier, then interpolates the
two output anchors. Intensity interpolates between linear SDR at the set
white and the expanded curve. At 0% the result is fixed-white PQ. At 100%
the configured anchors take full effect.

Saturation scales chroma around the mapped linear luminance. Its gain is
limited to keep all RGB channels between black and the intensity-adjusted peak
without moving luminance or changing the chroma direction. This keeps
highlights within the BT.2020 gamut. For PQ output, the pipeline applies
PQ and signals the synthetic BT.2020/D65 target peak through static HDR10
mastering metadata. MaxCLL and MaxFALL remain unknown. For HLG, the curve
uses the configured white and limits the peak to 1,000 cd/m². The converter
blends late layers in display light, inverts the reference OOTF and clips
scene components to the representable range before applying the HLG OETF.
The encoder keeps its negotiated HLG VUI through scene transitions.

The Vulkan converter test compares a neutral ramp, saturated patches and
translucent cursor against the CPU reference. It then encodes HEVC Main10
and compares samples decoded by FFmpeg. Game Mode device validation also
covers original SDR, PQ and scRGB bypass, and reconnect with the same and
different output settings.

### Optional NVIDIA TrueHDR

TrueHDR uses NVIDIA's Maxine VFX 1.3.1.0 runtime for Linux x86-64 with its TrueHDR
feature, on the same GPU as Vulkan capture. It needs an RTX graphics card (Turing or
newer) and, according to NVIDIA, driver 570.190, 580.82, 590.44 or a later one of the
same series. Pyroshine does not contain the runtime. There are two ways to get it:

- **Download it in the web interface**, the normal way: see [the steps](MANAGEMENT.md#download-nvidia-truehdr).
- **Install it yourself** and name its library: see [below](#a-runtime-of-your-own).

Pyroshine loads the runtime when the first eligible SDR frame arrives, and keeps it
until the server ends. The library in `MOONSHINE_TRUEHDR_LIBRARY` comes first. If that
is set but cannot be used, TrueHDR fails with the reason, and the downloaded runtime is
not tried. Which one there is gets looked up for every client connection, so a download
serves the next stream without a restart. The **TrueHDR environment** line of the
[health check](MANAGEMENT.md#diagnostics) names what was found; run the checks again after a
download. NVIDIA's runtime needs the server's `HOME`, which the packaged systemd unit
supplies.

#### The downloaded runtime

`true_hdr_runtime.rs` owns it. `true_hdr_runtime/pin.rs` holds the one release that is
downloaded: the HTTPS address at `pypi.nvidia.com`, the size and the SHA-256 of NVIDIA's
Python package, and path, size and SHA-256 of each of the 17 libraries and five license
files that are taken out of it. Nothing of this can be configured or chosen in a request.

| Step | What is checked |
| --- | --- |
| Download | Free space for the download, the unpacked files and 256 MiB more. HTTPS only, at most three redirects, 30 seconds without data. The size (announced and received) and the SHA-256 must be the pinned ones. Goes straight to the disk. |
| Unpack | Only the pinned files, each looked up by its exact name. Nothing else in the archive is written. Each must have its pinned size and SHA-256. |
| Put in place | Everything happens in a `.partial-…` folder and is synced. One rename gives it its name, `truehdr/<version>/` beside `state.toml`. Leftovers go at the next start or download. |
| Look up | The manifest `pyroshine-runtime.json` must list exactly the pinned files, and each must be a regular file of its size. |
| Load | In addition, a file whose change time (ctime) is not the one that was recorded at the installation is read, and must still have its pinned SHA-256. |

A folder that fails a check is not used. The log and the web interface say so, `"auto"`
uses ITM, and downloading it again replaces the folder. These checks find damage. They do not
protect against other programs of the same user, which can change the server's
configuration too.

The libraries are loaded by their paths in the pinned order with global symbols, so
`LD_LIBRARY_PATH` is not involved. Once they are loaded they stay mapped, and the runtime
opens its files again for another GPU. So the folder cannot be removed or replaced
until the server restarts. A folder of another release, from another version of Pyroshine,
is deleted when the server starts.

To move to another release, change `pin.rs`, and the VFX version in `true_hdr/vfx.rs` if it
differs. Then run the [download test](TESTING.md#nvidia-truehdr).

#### A runtime of your own

Put the absolute path of the runtime's `libVideoFX.so` in `MOONSHINE_TRUEHDR_LIBRARY`.
Make the matching VFX feature, model and CUDA 12 dependencies available to the loader for
the server process. A Core SDK without the TrueHDR feature cannot create the effect.

For a packaged server, an administrator can use an instance drop-in. Adjust
these example paths to the installed runtime and its dependencies. Use folders
managed by the administrator and keep the library search path scoped to the
service. Apply the unit after ongoing streams have ended.

```ini
[Service]
Environment=MOONSHINE_TRUEHDR_LIBRARY=/usr/local/VideoFX/lib/libVideoFX.so
Environment=LD_LIBRARY_PATH=/usr/local/VideoFX/lib:/usr/local/VideoFX/features/nvvfxtruehdr:/usr/local/VideoFX/external/cuda/lib
```

#### Use it

Set the [application backend](CONFIGURATION.md#auto-hdr-for-a-game-mode-application)
to `"true_hdr"` to require it, or use `"auto"` to try it with ITM fallback when
it cannot be set up or fails on a frame. For TrueHDR, choose a peak from 400 to 2000 nit and
retain 100% intensity and the default middle gray. Contrast and saturation
use the NVIDIA effect's scale. SDR white applies to separable SDR layers.
For static HLG output the effect's peak is capped at 1,000 cd/m². The
converter decodes its PQ result to display light before blending layers
and encoding HLG.
Check the `moonshine_core::auto_hdr` journal for the selected backend and any
fallback.

A frame that the effect fails on is converted with ITM, which then serves the
rest of the epoch; with `"true_hdr"` the stream ends and names the cause. The
next epoch tries the effect again, or 60 seconds after a failed setup. If CUDA
may still use the shared memory, that memory is never freed and TrueHDR stays
off until the server restarts. A Vulkan upload that does not finish stops the
stream, like any conversion the GPU does not finish.

Vulkan prepares the SDR game as Rec.709 gamma 2.2 RGBA8. An opaque-FD buffer
and two timeline semaphores share input and PQ RGB10A2 output with CUDA. The host
checks CUDA stream completion with a bounded wait before submitting downstream
Vulkan work, so a failed inference cannot leave an unsignaled GPU wait.
The converter then composites late SDR layers and writes P010. The effect and
CUDA stream are reused per GPU across epochs. Shared image and buffer resources
belong to the current epoch.

For a local Game Mode measurement, run `moonshine-bench --codec hevc --hdr`
with `--auto-hdr-backend true_hdr` or `--auto-hdr-backend vulkan_itm` on the same
SDR workload. The benchmark grants its loopback client permission to expand
SDR when the backend flag is supplied. The actual backend appears in the
journal. Client display verification requires a connected HDR client.

### HDR luminance diagnostics

Set `MOONSHINE_HDR_LUMINANCE=1` in the server process environment to measure
conventional 10-bit PQ frames in Game Mode. It is off by default. Add
`moonshine_core::hdr_luminance=trace` to `MOONSHINE_LOG` for peak and percentile
records at packet enqueue. Each record names the authorization generation and
frame number. Use the same log settings when comparing stream timings, and
leave this trace off for GPU cost measurements.

The converter measures visible BT.2020 RGB after scaling, HDR conversion and
late layers, at the input to YCbCr conversion. ST 2084 converts each component
to cd/m². The histogram uses linear-light BT.2020 luminance. It has a bucket for
values below 0.25 cd/m² and eight logarithmic buckets per doubling above that
point. Percentiles use the nearest rank and the midpoint on the logarithmic
scale (0.125 cd/m² in the first bucket). Separate peaks report weighted
luminance and the brightest RGB component. The measurement represents the
pre-quantization signal, before chroma subsampling and compression.

The optional analysis uses one GPU slot and one host readback slot of 1048
bytes each. A transfer makes the result available at the conversion's existing
timeline completion. The encoder passes an owned sample with the matching
packet future under the normal frame credit. Missing or invalid samples,
SDR frames, dropped frames and static re-encodes carry no measurement.
Reconnect orders the new generation behind the old frames, and a rebuild
releases the old slot. Enabling diagnostics alone leaves HDR signaling and
bitstream metadata unchanged.

The [hardware test](TESTING.md#hardware-tests) compares exact bin counts for
known PQ and Auto HDR patterns with late layers, including odd widths and
heights. Peak tolerance is 0.02 cd/m² plus 0.1% of the CPU reference. Percentile
tolerance is the larger of 0.125 cd/m² and 4.5% for the bin estimate. The same
test compares converter output bytes with analysis on and off and reports GPU
p50, p95 and p99 at 1080p and 2160p.

### HDR10+ metadata

[Game Mode negotiation](CLIENT_INTEGRATION.md#dynamic-hdr-offers-in-game-mode)
enables analysis for accepted HDR10+ streams on 10-bit NVENC HEVC PQ in
4:2:0 and 4:4:4, and on AV1 Main10 PQ when the selected Game Mode encoder
passes that profile's probe. With `encoder = "auto"`, Vulkan Video usually encodes
HEVC on NVIDIA GPUs, and those streams carry no HDR10+. Set
[`stream.video.encoder`](CONFIGURATION.md#streamvideo) to `"nvenc"` for it. The
[packed Nightjar opt-in](CLIENT_INTEGRATION.md#packed-full-chroma-in-game-mode)
uses a dedicated conversion variant for HEVC Main10 PQ on NVENC. It measures
the visible RGB after color conversion and composition, before writing the
carrier. The statistics exclude padded pixels and the carrier's chroma rows.

The encoder path uses the same
conversion slot to measure the maximum of each RGB component, mean MaxRGB
with 0.1 cd/m² input steps, and the MaxRGB distribution. The distribution
uses the luminance histogram's bin boundaries and clamps percentile estimates
to the measured maximum. Content statistics use absolute ST 2084 units.
The single-window Application 4 version 1 message leaves tone mapping to the
receiver.

The packet consumer adds registered T.35 metadata to a native PQ or Vulkan
ITM picture with a valid sample. HEVC carries it in a prefix SEI before its
first coded slice. AV1 carries it in a sized metadata OBU after the temporal
delimiter, sequence header and any static metadata, before the frame or
frame header OBU. Key frames retain MDCV and CLLI. An existing HDR10+
registration is preserved.
A static re-encode carries the sample of the exact converted pixels it
replays within the same authorization. A new capture replaces that sample,
including on SDR, TrueHDR or missing measurements. A failed conversion or
new authorization clears it. SDR, TrueHDR and frames without a valid
matching sample use their ordinary signaling. Use `moonshine_core::hdr10_plus=trace` to
correlate inserted metadata with the authorization generation and frame number
before packetization. Confirm receipt and use separately on the decoder.

### Dolby Vision 8.1

In **Settings → Video → Picture**, check that **HDR** is on and turn on
**Dolby Vision**. Under **Capture and encoding**, an advanced setting, set
**H.264/HEVC/AV1 encoder** to **NVENC**: **Automatic** usually takes Vulkan Video
on NVIDIA GPUs, which has no Dolby Vision. Save and restart Pyroshine. Dolby Vision
is off by default and is also available as
[`compositor.dolby_vision`](CONFIGURATION.md#compositor).
Use Game Mode and a compatible client that offers Direct Surface with
limited-range HEVC Main10 4:2:0 PQ. With Dolby Vision disabled the host uses
the [negotiated fallback](CLIENT_INTEGRATION.md#dynamic-hdr-offers-in-game-mode).
Pyroshine uses the MIT-licensed
[`dolby_vision` crate](https://github.com/quietvoid/dovi_tool/tree/main/dolby_vision)
to serialize CM v2.9 metadata.

After native PQ or scRGB conversion, the same-frame MaxRGB distribution
provides L1 brightness statistics. The minimum uses the lower bound of
the first occupied bin. The mean is weighted in PQ code space and the
peak uses the measured maximum. The consumer adds one Annex B NAL 62
after the base picture. Mapping is identity. The HDR10 MDCV and CLLI
remain on key frames. Each IDR refreshes the scene metadata. Changes
in mean and peak PQ between coded frames can also mark a scene refresh.

SDR, Auto HDR and frames without a valid matching sample use the
ordinary base signaling. Entry into or exit from native HDR metadata
requests an IDR. Replays use only the sample of the converted pixels
within the current authorization. A new authorization clears the
sample and scene state. Use `moonshine_core::dolby_vision=trace` to
correlate RPU insertion with the generation, coded frame and IDR.
On Moonlight Enhanced 1.3.9 (1728), a session that already activated
`dvh1` can retain that decoder when it returns to SDR. Use **HDR10
Only** and resume for content that alternates between HDR and SDR on
that client.

### Dolby Vision 8.4

The same Dolby Vision setting enables profile 8.4 for clients that offer it with
Direct Surface and request limited-range HEVC Main10 4:2:0 HLG. The probe
must select NVENC for that HLG profile. The base keeps its HLG VUI and
empty static HDR control block. Use the same stream settings with the
base-only preference to compare HLG presentation on the client.

The converter measures the display light represented by the clipped HLG
scene components. This covers native PQ and scRGB input, and SDR at
reference white while the stream stays in HLG. Dolby Vision 8.4 keeps
Auto HDR inactive for the entire authorization. The consumer appends the
single-layer RPU with the HLG-to-PQ polynomial and MMR reshaping from
the Dolby Vision crate. It uses the 1,000 cd/m² HLG reference for
the metadata template and refreshes the scene at random access points.
Each authorization starts with fresh samples and RPU state.

### HLG output

Game Mode can produce BT.2020 HLG on 10-bit HEVC and AV1 in 4:2:0 or
4:4:4 after the encoder and conversion probes for that codec and chroma
profile pass. The compositor keeps its native PQ and
linear scRGB inputs. The converter applies the ST 2084 EOTF to PQ or
maps scRGB at 80 cd/m² per unit, with a linear BT.709 to BT.2020 gamut
conversion for scRGB. It composites late layers in display light.
The inverse BT.2100 OOTF uses a 1,000 cd/m² reference peak, zero black
and system gamma 1.2. The HLG OETF maps the result to the coded signal,
clipping scene components at the coding limits.

SDR service surfaces and late overlays use 203 cd/m² for reference
white, about 75% HLG signal. HLG stays active across SDR and native
HDR content in the same epoch. The epoch carries HLG VUI and no PQ
mastering, content light or HDR10+ metadata. The Dolby Vision 8.4 path
adds RPU when negotiated. Wayland input still uses the supported SDR,
PQ and scRGB color descriptions. See [client negotiation](CLIENT_INTEGRATION.md#dynamic-hdr-offers-in-game-mode).

### HDR applications in an SDR stream

An application can keep presenting HDR when the client is SDR, for example after a
reconnect from another device. Composition then converts it in its texture draw with
the highlight roll-off of ITU-R BT.2390 (EETF): from the picture's peak to SDR white,
which stands for 203 nits. Light below a knee, about 88 nits for a 1000-nit picture, is
unchanged; 203 nits becomes 229 of 255, and brighter light keeps its steps up to the
peak. The curve scales a color by its brightest channel, so highlights keep their hue,
and a color outside BT.709 loses saturation instead of a channel.

The peak is the declared MaxCLL, or else the mastering display's, between 400 and
2000 nits. 0 and 10000 nits, the limit of PQ, count as undeclared; the peak is then
1000 nits. SDR surfaces are never changed, and HDR streams are not affected. Desktop
Mode captures the desktop's own SDR picture.

## Wine and Proton

Pyroshine exposes both the embedded compositor's `WAYLAND_DISPLAY` and ordinary
XWayland `DISPLAY`. Backend selection remains an application/runtime choice.
Do not remove `DISPLAY` globally: Steam and applications requiring X11 continue
to use normal XWayland.

Wine's Wayland driver has been enabled by default since Wine 10, while X11 takes
precedence when both displays exist. To select Wayland for an individual Wine
command, use `env -u DISPLAY wine /path/to/game.exe` as that application's
configured command. See the [upstream Wine release notes](https://github.com/wine-mirror/wine/blob/wine-10.0/ANNOUNCE.md#wayland-driver).
This selects the backend; it does not guarantee that a particular runtime/game
can declare HDR.

For a GE-Proton build with automatic HDR detection, select Wine Wayland in
the game's Steam launch options:

```text
PROTON_ENABLE_WAYLAND=1 %command%
```

For Lutris, set `PROTON_ENABLE_WAYLAND=1` in the game's environment instead.
GE-Proton detects HDR from the output when the game and presentation path
support it. `PROTON_ENABLE_HDR` is a legacy override. Some games also
require enabling HDR in their own settings. See [GE-Proton's HDR guidance](https://github.com/GloriousEggroll/proton-ge-custom#hdr).

Wine's Wayland driver presents the game on a subsurface above a transparent
placeholder toplevel. The compositor exports that subsurface directly when it
fills the stream resolution, so a fullscreen Wine/Proton Wayland game with HDR
reaches the encoder without composition. A window smaller or larger than the
stream is still scaled by composition. The composition reason appears in the
web interface and its `stats` events (`capture.path`), and each new scaling mismatch is
logged once as `Scaling the focus window to the output`.

Check Steam Input with the Wayland driver. Some Proton builds (for example
proton-cachyos 11.0-20261005) set `PROTON_NO_STEAMINPUT=1` whenever
`PROTON_ENABLE_WAYLAND=1`, so a game whose Steam controller configuration
emulates a gamepad receives only the raw controller; a PlayStation controller
then does nothing in such a game while an Xbox controller still works. Current
GE-Proton keeps Steam Input when the game's Steam Input setting is enabled. For
an affected build, re-enable it per game:

```text
PROTON_ENABLE_WAYLAND=1 PROTON_NO_STEAMINPUT=0 %command%
```

The application/runtime and Mesa's normal Wayland presentation implementation
must emit color-management requests. Mesa can translate native Vulkan color
spaces and HDR metadata to these standard requests; Pyroshine does not hook
`vkSetHdrMetadataEXT` or any other Vulkan application call. Protocol presence,
actual declarations and frame diagnostics are the evidence of HDR, not the
runtime name, Steam App ID, buffer depth or HDR launch option alone. The
[standard protocol definition](https://gitlab.freedesktop.org/wayland/wayland-protocols/-/blob/main/staging/color-management/color-management-v1.xml)
defines the color encodings and units.

XWayland applications continue rendering through their normal XWayland surface.
Legacy XWayland HDR that required Vulkan interception is intentionally
unsupported. An application without a native color declaration is captured as
SDR, even in an HDR-capable negotiated session.

## Upgrade migration

Restart the server and all running applications after upgrading. Native package
upgrades remove their former package-owned layer library/manifests; postinstall
also removes the old portable manifests in `/etc`. The portable installer
removes its old layer library and both portable manifest names. Nix no longer
exports a layer package or adds it to the graphics driver path.

For a previous manual installation, remove only Pyroshine/Moonshine's obsolete
artifacts (leave other Vulkan layers alone):

```sh
sudo rm -f /usr/lib/libmoonshine_wsi.so \
  /usr/share/vulkan/implicit_layer.d/VkLayer_moonshine_wsi.json \
  /usr/share/vulkan/implicit_layer.d/VkLayer_pyroshine_wsi.json \
  /etc/vulkan/implicit_layer.d/VkLayer_moonshine_wsi.json \
  /etc/vulkan/implicit_layer.d/VkLayer_pyroshine_wsi.json
```

Remove old activation/diagnostic variables from shell profiles, systemd
environment files, application `env` entries and launch wrappers:
`ENABLE_MOONSHINE_WSI`, `DISABLE_MOONSHINE_WSI`, `MOONSHINE_WSI_*`,
`MOONSHINE_WAYLAND_DISPLAY`, `MOONSHINE_HDR`, `MOONSHINE_LIMITER_FILE`, and any
`VK_INSTANCE_LAYERS` entry selecting `VK_LAYER_MOONSHINE_wsi`. These have no
replacement settings. Obsolete application environment entries are rejected
with a diagnostic, following the existing launch-environment validation path.
Launch units also unset inherited activation/private-display variables from
the user manager. There was no separate typed WSI configuration to migrate.

Do not retain the old Steam dynamic-FPS/HDR advertisements used by interception:
`STEAM_GAMESCOPE_DYNAMIC_FPSLIMITER` and `STEAM_GAMESCOPE_HDR_SUPPORTED` are no
longer set by Pyroshine. Ordinary Steam overlay and input integration remains.

## Optional frame limiting

The removed layer also capped frame rates. Pyroshine does not intercept
presentation for that again: the optional [`[frame_limit]`](CONFIGURATION.md#frame_limit)
setting asks games to limit themselves through limiters already in their
process (DXVK and vkd3d-proton under Proton, or MangoHud's Vulkan layer when the
user installed and selected it). It only sets environment variables in the
application's sandbox, one limiter per launch, and never overrides values the user
set. Capture pacing stays authoritative: a game limited to the stream rate and
a game that renders faster are captured the same way.

## Runtime acceptance

Build with `cargo build --release --workspace`. Use the pinned PyroWave library
from [building from source](BUILDING.md#build). The commands below run
the production session/capture/encoder path, with loopback transport. They do
not validate Moonlight decoding or a client's physical HDR display. Close an
existing Pyroshine session before running the benchmark: it competes for the GPU.

Enable `MOONSHINE_LOG=moonshine_core=debug` for server color/path diagnostics and
`WAYLAND_DEBUG=1` in the test application's `env` configuration for wire events.
Keep `stream.video.log_stats = true`. Save server logs and
the application's output (`stdout = "journal"`, then `journalctl -t '<title>'`)
while it runs.
Look for `Native Wayland color state committed`, declared primaries/transfer
function/metadata, `Content switched to HDR (BT.2020/PQ)` or scRGB, `Capture path
changed`, and direct/composited frame counters. A mode negotiated with `--hdr`
alone does not prove HDR content.

### A — SDR Wayland

```sh
target/release/moonshine-bench --codec h264 --duration 30 --warmup 4 -- \
  /usr/bin/vkcube --wsi wayland --width 1920 --height 1080
```

Repeat from Moonlight using the same application. Verify image, keyboard/mouse,
focus, cursor, resize and fullscreen. Without overlays/scaling the eligible
surface should use direct export. `--wsi wayland` here is vkcube's standard
backend selector, not a Pyroshine layer setting.

### B — SDR XWayland

Repeat A with `--wsi xcb`; also test an actual XWayland Proton game. Verify
ordinary XWayland surface presentation, correct SDR and input, direct export
when eligible, and absence of the old layer using D.

### C — native HDR

Connect an HDR-capable Nightjar or Moonlight client using HEVC or AV1 with HDR
enabled. Launch a native Wayland HDR game or a supported Wine/Proton Wayland
game with the runtime-specific configuration above. Save its color protocol
trace and Pyroshine's committed surface/frame diagnostics.

Test PQ and FP16 scRGB sources separately with a known luminance/chromaticity
ramp. PQ must remain `Bt2020Pq` on direct export; scRGB must remain
`ScrgbLinear`. Composition normalizes HDR to PQ once. Check supplied mastering
primaries, white point, min/max luminance and MaxCLL/FALL in encoder/control
diagnostics or decoded HDR SEI/OBU; client HDR mode and measured highlights must
match. Switch HDR→SDR→HDR, alternate two games with different metadata, destroy
the HDR game, and verify there is no stale metadata or inferred HDR on an
undeclared 10-bit/FP16 source. Repeat with cursor, Steam overlays, forced
composition, HEVC/AV1/PyroWave and 4:4:4 modes supported by the client/GPU.

mpv with a tagged PQ test file is a useful server probe:

```sh
target/release/moonshine-bench --hdr --codec hevc --duration 30 --warmup 4 -- \
  mpv --no-config --no-audio --vo=gpu-next --gpu-api=vulkan \
  --gpu-context=waylandvk --target-colorspace-hint=yes \
  --target-colorspace-hint-mode=source --loop-file=inf --fullscreen /path/to/pq.mkv
```

For a scRGB probe use mpv's target mode with `--target-prim=bt.709
--target-trc=linear --target-peak=10000 --target-colorspace-hint-mode=target`;
verify the actual declaration rather than assuming the selected options worked.
Add `--composited` or `--cursor moving` to the benchmark to exercise mixed scenes.

### D — layer absence

Set `VK_LOADER_DEBUG=layer` in the application's test environment and inspect
its launch journal. No Pyroshine/Moonshine layer should appear in the loaded
layer chain. During a benchmark:

```sh
# The sandbox's init runs the application as its first non-systemd child.
init=$(pgrep -f -- '__moonshine-sandbox-init' | head -n1)
pid=$(pgrep -P "$init" | while read -r p; do [ "$(cat /proc/$p/comm)" != systemd ] && echo "$p"; done | head -n1)
rg 'lib(moonshine|pyroshine)_wsi' /proc/"$pid"/maps
tr '\0' '\n' < /proc/"$pid"/environ | \
  rg 'ENABLE_MOONSHINE_WSI|MOONSHINE_WAYLAND_DISPLAY|VK_INSTANCE_LAYERS'
```

Both searches should have no matching activation/library entries. Loader
enumeration can find a leftover host installation without loading it; remove
that obsolete installation using the migration steps. Package contents must
contain neither the library nor its manifests. Inspect the actual game process
when a launcher (such as Steam) is the sandbox's first child.

### E/F — Steam and previous failures

Through a real Moonlight session, test Steam, Steam Input/controller feedback,
a Wayland game, an XWayland game, Steam Overlay opening/closing, menu dropdowns,
notifications, keyboard/mouse/cursor and returning to Steam after game exit.
Run at least two games simultaneously, repeatedly switch focus, rapidly
launch/close/relaunch, and change resolution/fullscreen/windowed modes to force
ordinary driver swapchain recreation. Include games previously needing layer
workarounds. Run disconnect/reconnect, unchanged-mode resume and changed
resolution/HDR/codec cases from [reconnect validation](reconnect-validation.md).
Record errors, frame continuity and resource counts across repeated cycles.

### Performance and automated GPU checks

Use matching source, GPU clocks, codec/mode, warmup and duration before/after;
avoid concurrent compilation. Record CPU/RSS/fds, GPU utilization (driver tool),
latency distributions, direct/late/composited percentages, conversion timing,
DMA-BUF cache activity and dropped frames. Repeat clean, cursor and overlay
scenes separately. See [benchmarking](BENCHMARKING.md) for the normal counters;
allocator profiling and physical client latency require additional tooling.

```sh
cargo test -p moonshine-core native_color_draw -- --ignored --nocapture
cargo test -p moonshine-core invalid_native_color_constructors -- --ignored --nocapture
cargo test -p moonshine-core xwayland_tests -- --ignored --test-threads=1
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core converter_matches_reference -- --ignored --nocapture
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core \
  gpu_import_after_source_owner_teardown_and_fd_reuse -- --ignored --nocapture
```

These include GPU color swatches (PQ identity, 80-nit scRGB, SDR reference white,
alpha), malformed-client isolation, existing conversion formats/ranges, source ownership, and real XWayland
focus/overlay/lifetime contracts. CPU tests cover committed surface state,
synchronized children, metadata isolation, HDR/SDR transitions, destruction and
undeclared high-precision buffers. Passing them does not replace the live client,
game, controller and HDR-display checks above.

For packaging checks, build the workspace first, build the pinned PyroWave
library, then run `VERSION=<version> nfpm package --config nfpm.yaml
--packager deb --target /tmp/pyroshine.deb` with the workspace version from
`Cargo.toml` (repeat for `rpm` and `archlinux`). Inspect the payloads with `bsdtar`; neither a
custom Vulkan library nor an implicit-layer manifest should be present. Execute
the release workflow's portable staging block and inspect that archive too.
On a Nix host, run `nix build .#moonshine` and inspect `result/`; evaluate a NixOS
configuration with the module enabled to check the driver path and service.
