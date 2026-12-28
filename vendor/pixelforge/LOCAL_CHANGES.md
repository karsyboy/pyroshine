# Local Pixelforge patches

Base: https://github.com/hgaiser/pixelforge, the revision recorded in
`../pixelforge-patches/UPSTREAM` (v0.18.1, `7f28be4b8e45ec5f2f7753ad7227fc03359ee9bc`).
The crate files Pyroshine builds (`Cargo.toml`, `src/`, `shader/`, license, README,
changelog) are copied with their BSD-2-Clause license, with `benches/` and `tests/`
so the crate builds and tests on its own: the manifest names a bench target and
the decoder's unit tests embed the H.264 samples in `tests/data`. This directory is generated:
it is exactly that revision plus the numbered patches in `../pixelforge-patches/`.

`moonshine-core` keeps depending on the upstream Git tag; the workspace `[patch]` in
the root `Cargo.toml` substitutes this directory, so `Cargo.lock` changes only the
source of `pixelforge`. Nix builds it as part of the source tree. From v0.12 Pixelforge
uses `pixelforge-ash` (a crates.io release of the ash revision it used before), so
`moonshine-core` depends on the same package for its `ash` types.

## Changes from upstream

| Patch | Change | Why |
| --- | --- | --- |
| `0001-encoder-64-align-input-image-widths-for-NVIDIA-8-bit.patch` | Encoder input images are 64 texels wide-aligned (within `maxCodedExtent`); pictures keep the coded width through `codedExtent`. | NVIDIA's encoder reads the chroma plane of 8-bit 2-plane 4:4:4 inputs with twice the 64-aligned luma pitch; at widths with `width % 64` in 1..=32 (1360, 1440, 2400, ...) the decoded chroma was sheared. Verified on an RTX 3080 (driver 615.78). |
| `0002-h265-complete-main-444-profile-constraints.patch` | Complete the VPS/SPS Range Extensions bit-depth and lower-bit-rate constraints for HEVC 4:4:4 before caching the headers. | Vulkan StdVideo does not expose these flags; NVIDIA writes zeros, so FFmpeg cannot select Intel VAAPI Main 4:4:4 hardware decoding. Normalizing the headers enables 8/10-bit decoding without changing coded pictures. |
| `0003-encoder-capabilities-and-image-extents.patch` | Public `EncoderCapabilities::query` on upstream's `EncodeProfile`, with the coded extent and the allocated input-image extent; `Encoder::capabilities`, `coded_extent` and `input_image_extent`. | Pyroshine uses the actual image bounds without duplicating profiles or the maintained NVIDIA padding rule. Extent arithmetic rejects overflow and device-limit violations before allocating resources. |
| `0004-select-capture-device-by-drm-and-pci-identity.patch` | Add a DRM/PCI selector to context construction and clean up the instance on failed setup. | Select the opened capture GPU, with no fallback to another GPU when support or identity is unavailable. Pyroshine independently verifies the resulting device. |
| `0005-encoder-allocate-DPB-images-at-the-input-image-width.patch` | DPB images use the 64-aligned input-image width; pictures keep the coded extent. | NVIDIA writes reconstructed 8-bit 4:4:4 chroma with the same mis-computed pitch as patch 0001. At coded width the writes overran the DPB image: reference corruption growing over P frames (chroma errors of ~200 codes at 1440x768 H.264 4:4:4) and, when the overrun reached unmapped memory, an NVENC MMU fault (Xid 31) and `ERROR_DEVICE_LOST`. Verified on an RTX 3080 (driver 615.78). |
| `0006-av1-code-frames-on-the-coded-picture-grid.patch` | AV1 `max_frame_*` and picture `codedExtent` use the requested size rounded up to `codedPictureAlignment`, at least 8x8 (within the coded extent); `render_size` keeps the requested size. Replaces upstream v0.12's `coded_size`, which sizes only the sequence header to the grid. Exposes `EncoderCapabilities::av1_frame_extent`. A display-sized DMA-BUF input is copied, not encoded in place, when the grid frame is larger. | Implementations code AV1 on that grid but read the source only within `codedExtent`. RADV (8x2) coded 1365x767 as 1368x768 with a black last row, which clients that ignore `render_size` display. |
| `0007-context-compute-only-selected-device-without-encode.patch` | Encode support requires `VK_KHR_video_queue` and `VK_KHR_video_encode_queue` as well as a video encode queue family; each unsupported codec keeps a reason (`encode_unsupported_reason`); `allow_without_encode()` builds a compute/transfer-only context on the selected device; the video queue extension is enabled only with an encode or decode queue. | Intel Xe2/Xe3 (verified: Arc B390, Mesa 26.2.4) expose no Vulkan Video encode, so Pyroshine could not start there even for PyroWave, which encodes with compute. With `ANV_DEBUG=video-encode` ANV reports an encode queue family without the extensions, and device creation failed with `ERROR_EXTENSION_NOT_PRESENT`. |
| `0008-encoder-validate-rate-control-capabilities.patch` | `EncoderCapabilities` carries the profile's `rateControlModes` and `maxBitrate`; `check_rate_control()` rejects an unsupported `RateControl` mode or a bitrate above the maximum, and encoder creation applies it. | Both are valid-usage requirements drivers do not report. ANV's Gen12 encoder (UHD 730, `ANV_DEBUG=video-encode`) offers only disabled rate control, yet a CBR encoder was created; an RTX 3080 limits H.264 and HEVC to 120 Mbps, and higher client bitrates were passed through. |
| `0009-context-report-queue-family-foreign.patch` | Report through `has_queue_family_foreign()` whether `VK_EXT_queue_family_foreign` is enabled. | VA-API surfaces come from another driver than the Vulkan device that writes them. Their ownership transfers must use `VK_QUEUE_FAMILY_FOREIGN_EXT`; `VK_QUEUE_FAMILY_EXTERNAL` only covers the same device and driver identity. Upstream enables the extension with the `dmabuf` feature. |
| `0010-encoder-clamp-live-CBR-bitrate-changes.patch` | `Encoder::set_bitrate` clamps a requested CBR target to the startup bitrate and the profile's `maxBitrate`, rejects CQP/VBR and zero, and applies it through upstream's `set_rate_control`; `Encoder::next_display_order` exposes the next actual display order. | Upstream v0.13 changes a running encoder's rate control without RESET (keeping the session and DPB), but refuses a peak above the startup one; Pyroshine's rate adaptation asks for any target and takes the accepted one. Failed attempts can consume display order. |
| `0011-context-keep-a-graphics-queue-beside-compute.patch` | A context that creates its own device also creates a queue on the first graphics-and-compute family, exposes it as `graphics_queue_family()`/`graphics_queue()`, and shares encoder input images with it; the graphics queue gets its own lock in upstream's per-queue `QueueLocks`. Adopted devices report their compute family. | Upstream selects a compute family without graphics when the device has one (RADV, NVIDIA), which left no graphics queue. Pyroshine's `conversion_queue = "graphics"` converts there to avoid compute-queue starvation under a GPU-bound game. |
| `0012-encoder-signal-the-sRGB-transfer-for-sRGB-encoded-in.patch` | Add `ColorDescription::srgb()` (H.273 transfer 13); H.264/H.265 VUI and, since upstream v0.18, AV1 carry the code point as is. | Pyroshine converts sRGB framebuffers to YCbCr without a transfer change. Signaled as BT.709 transfer, decoders apply BT.1886 and show SDR darker and with more contrast than the host (and than PyroWave, which signals sRGB). |
| `0013-encoder-signal-the-4-2-0-chroma-sample-position.patch` | Add `ColorDescription::chroma_location` (`ChromaLocation`, default `Left`), written as H.264/H.265 VUI `chroma_loc_info` and AV1 `chroma_sample_position`, for 4:2:0 only. | Upstream always signals left-sited 4:2:0 chroma, which its own RGB conversion produces. Pyroshine's converter centers H.264/HEVC chroma (2x2 mean) and left-sites AV1 chroma, which has no centered code. |
| `0014-host-query-reset-for-idle-query-pools.patch` | Query and enable Vulkan 1.2 `hostQueryReset` when supported on an owned device; expose `VideoContext::has_host_query_reset()` and use `vkResetQueryPool` for idle per-slot encoder queries, retaining command-buffer resets as fallback. Adopted devices report unsupported. | RADV implements `vkCmdResetQueryPool` with a meta-compute dispatch. Encoder slots return to recording only after their encode fence signals, and the converter waits its fence before reuse, so the host resets avoid that dispatch without resetting in-flight queries. |
| `0015-direct-storage-input-slots.patch` | Query driver support for `VIDEO_ENCODE_SRC_KHR \| TRANSFER_DST \| TRANSFER_SRC \| STORAGE` with `MUTABLE_FORMAT \| EXTENDED_USAGE` on 2-plane YCbCr encode inputs; when supported, allocate per-slot `PLANE_0`/`PLANE_1` integer `STORAGE` views (`R8_UINT`/`R8G8_UINT` or `R16_UINT`/`R16G16_UINT`) and expose them via `InputSlot::storage_views()`. Strip `STORAGE` from the multi-planar video encode view. | Lets `InputConverter` write converted luma and chroma samples directly into the encoder input image, eliminating the 25–50 MB/frame staging buffer copy on bandwidth-constrained GPUs (cutting 4K P010 conversion on Radeon 760M from ~2.46 ms to ~1.30 ms) while falling back cleanly on drivers without direct storage support. |
| `0016-recycle-bitstream-buffers.patch` | Add a bounded `PacketBufferPool` inside `EncodePipeline` (exposed via `Encoder::packet_buffer_pool()`) so the readback completion thread reuses caller-recycled `Vec<u8>` allocations instead of allocating fresh buffers per frame. | 4K HEVC/H.264/AV1 frames (150 KiB–3 MiB) exceed glibc's `M_MMAP_THRESHOLD`; recycling already-faulted buffers across `pixelforge-enco` and `video-packetize` eliminates per-frame `mmap`/`munmap` page-fault overhead without changing `EncodedPacket` ownership or `flush()` semantics. |
| `0017-video-reuse-retired-timeline-semaphores.patch` | Retired timeline semaphores are kept with the last value their owner committed; `TimelineChain::new` reuses one whose counter has reached that value and continues above its current value. The encoder, colour converter and PyroWave command stream retire their timelines this way. | Upstream destroys retired semaphores only with the context. Pyroshine keeps one context for a whole session and rebuilds the encoder on every reconfiguration, so the semaphores piled up; NVIDIA backs each timeline semaphore with a `/dev/nvidia0` descriptor, and an RTX 3080 (driver 615.78) session grew by two descriptors per rebuild. Reuse keeps points handed out by the old owner satisfied. |
| `0018-vulkan-high-queue-global-priority.patch` | Enable `VK_KHR_global_priority` (or `VK_EXT_global_priority`) when supported and request `VK_QUEUE_GLOBAL_PRIORITY_HIGH_KHR` on Pixelforge's compute and video-encode queues, falling back transparently to `MEDIUM` on `vkCreateDevice` rejection (e.g. without `CAP_SYS_NICE`) and logging the granted priority. | Keeps conventional color conversion (`InputConverter`) and Vulkan Video encoding from queueing behind GPU-bound game workloads when `moonshine` runs with `CAP_SYS_NICE`. |
| `0019-encoder-run-a-hook-on-the-readback-thread.patch` | `EncodeConfig::with_readback_thread_start` takes a function that the bitstream readback (completion) thread runs first. | Every finished frame waits for that thread to wake up. Pyroshine asks for a short scheduler slice on it (`session/scheduling.rs`), which only the thread itself can do. |

Upstream v0.10.0 provides the former DPB setup-barrier patch: its
`record_dpb_barriers` orders the setup slot's transition and reconstructed-picture
write with synchronization2 video-encode stages and access flags (beab874).
Upstream v0.11.0 provides the former typed-error patch (`PixelForgeError::Vulkan`
keeps the call and result, and a lost device is always `DeviceLost`) and the
former converter foreign-queue patch (its colour converter is now private and
acquires shared memory from `VK_QUEUE_FAMILY_FOREIGN_EXT` when enabled).

Upstream v0.12 adds B-frames (off by default; Pyroshine never enables them, since
they add a frame of latency), turns H.264 deblocking on, drops the H.264 CBR QP
bounds and enables AV1 CDEF and loop restoration. Its 8x8 minimum H.265 coding
block made NVIDIA encode about ten times slower and was reverted to 16x16 in
v0.12.1.

Upstream v0.13.0 provides the former live-CBR patch's session-preserving rate
control change (`Encoder::set_rate_control`, ENCODE_RATE_CONTROL without RESET),
so patch 0010 is now only the clamping `set_bitrate` wrapper. It also locks each
queue: callers that submit to a context queue themselves must use
`VideoContext::submit`/`submit2`/`wait_queue_idle`. `invalidate_reference_frames`
returns whether references were invalidated, and the next frame after an
invalidation reports `is_recovery_frame`.

Upstream v0.14.1 keeps the H.264 and H.265 DPB within the stream's level
(`CommonInitRequest::max_dpb_pictures`, measured on the aligned coded extent)
and aligns the bitstream buffer size to the device. Patch 0003 replaces the
request's `align_unit` with the device-derived coded extent; the level limit
reads that same extent, so the rebase only moved context lines.

Upstream v0.14.0 splits instance creation out (`VideoInstance`,
`VideoContextBuilder::build_on`), so contexts made one after another can share
one Vulkan instance and the driver is not unloaded between streams. Patch 0004's
instance clean-up on failure now covers only `VideoInstance` creation.

Upstream v0.15.0 locks every queue of a context for device-wide calls
(`VideoContext::lock_all_queues`, returning a `QueueGuard`; `lock_queue` returns one
too), reads the bitstream back from host-cached memory, fixes decoder slot reuse and
frame lifetimes, and writes Cr to its own byte in its 8-bit 4:4:4 RGB conversion,
which Pyroshine's own converter never runs. Patch 0011's graphics queue is one of
the locked queues, so `lock_all_queues` covers it. Its optional `pyrowave` feature, a
compute-shader PyroWave encoder, stays off: Pyroshine's PyroWave is the vendored
library in `../pyrowave`. Patches 0004 and 0007 sit beside the builder's new
`device_owner` and `required_pyrowave` fields, so a selected device may also be
compute-only for PyroWave; patch 0006 now changes the encoder's `input_plan`, which
moved within `src/encoder/external.rs`.

Upstream v0.16.0 writes H.264/H.265 VUI (and H.265 VPS) timing info from
`EncodeConfig::frame_rate`, changes a running encoder's frame rate
(`Encoder::set_frame_rate`), adds opt-in acknowledged references
(`EncodeConfig::with_acknowledged_references`, Moonlight's LTR frames; Pyroshine
does not enable them), limits H.264 marking operations per slice header, adds HLG
output and RGB-source scaling in its colour converter, drops the encoder's
converter before its images and waits for the device to go idle before a context
destroys a device it created. Patch 0010's `set_bitrate` sits beside the new
`set_frame_rate` and `frame_rate`; patch 0013 keeps upstream's new
`vui_timing_info_present_flag` in the H.265 VUI flag list and still replaces its
fixed left-sited chroma location; patch 0016's `PacketBufferPool` import joins
`FrameRate`. Patch 0003's changes to `codec.rs` and the H.264/H.265 `init.rs`
merged with upstream's acknowledged-reference changes without edits.

Upstream v0.17.0 adds packed 4:4:4 (`EncodeConfig::with_packed_yuv444`, only in its
own colour converter) and `VideoContext::supports_encode_size`. Patch 0003 makes
that check use `EncoderCapabilities`, the rule the encoder itself follows, and
drops upstream's second copy of the rule (`aligned_extent`).

Upstream v0.18.0 writes the AV1 level that the picture size and frame rate need
instead of always 3.1, adds BT.601 output and passes the H.273 colour code points
to AV1 unchanged. Patch 0006 computes the level from its own frame extent, and
patch 0012 no longer needs its AV1 mapping.

Pyroshine converts frames itself and submits them with
`Encoder::submit(Frame::input(slot))` from a YUV `Source`, so none of upstream's
RGB conversion paths run; the stream colour is `StreamColor::Other` with the
converter's description.

## Updating

Never edit this directory by hand. Follow the shared
[maintenance workflow](../README.md) for patch creation, upstream review,
regeneration, Cargo/Nix coordination and drift checks.

```sh
scripts/vendor-pixelforge.sh
scripts/vendor-pixelforge.sh --check
scripts/vendor-pixelforge.sh --test
```

Remove a patch only when upstream provides its behavior, retaining the width
and HEVC profile contracts described above.

## Validation

`scripts/vendor-pixelforge.sh --test` runs the crate's unit tests, including
profile/capability chains, coded/image bounds, rate-control limits, strict device
identity selection, the width rule in `src/encoder/resources.rs` and HEVC profile/header regression
tests in `src/encoder/h265/profile.rs`, from a temporary copy. The
hardware check is the conventional encode/decode fixture on an NVIDIA GPU, whose
default extents include affected widths:

```sh
MOONSHINE_TEST_GPU=1 cargo test --release -p moonshine-core encode_decode_matches -- --ignored --nocapture
```

For HEVC 4:4:4 compatibility, save streams from the streaming CBR fixture
(`stream_encode_decode_matches_reference_on_gpu`, with
`MOONSHINE_TEST_E2E_SAVE_DIR=/tmp/streams`) and decode them on the intended client
GPU. Require VAAPI output and a `hwdownload` filter to prevent FFmpeg from hiding
a hardware failure with software fallback. Check both 8-bit and 10-bit, and
repeat 4:2:0, initial connection and reconnect in Nightjar or Moonlight. See
[the pipeline validation guide](../../docs/PIPELINE_OPTIMIZATION.md#measurement-and-changes-needing-more-proof).

Patch 0008's rate-control check is covered by the unit test
`unsupported_rate_control_and_excess_bitrate_are_rejected`; on hardware, the
capability probe (`moonshine-bench --capabilities`) of a UHD 730 with
`ANV_DEBUG=video-encode` must report its profiles as lacking constant-bitrate
rate control instead of advertising them.

Validate selection on each GPU host with the opened render node (use a different
path when needed):

```sh
MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_RENDER_NODE=/dev/dri/renderD128 \
  cargo test -p moonshine-core capture_device_selection_on_gpu -- --ignored --nocapture
```

The converter/encode fixtures use that same selected capture context. Run them
on AMD and NVIDIA, including the streaming configuration, input-slot rotation
and static recovery. Client initial connection/reconnect, SDR/HDR and both
encoder families remain hardware acceptance checks. The selector does not
create a cross-device capture path.

On a multi-GPU host where one adapter lacks Vulkan Video encode, verify that
requesting it fails without selecting the encoding adapter, and that the
compute-only context patch 0007 allows is built on that same adapter:

```sh
MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_UNSUPPORTED_RENDER_NODE=/dev/dri/renderD129 \
  cargo test -p moonshine-core capture_device_without_encode_support -- --ignored --nocapture
```

The encode/decode matrix shares a capture context across cases, like production,
and its streaming fixture uses 100 Mbps (within the RTX 3080's 120 Mbps H.264
profile limit). Run it as one process with the default extents on NVIDIA: the
H.264 4:4:4 1360-then-1440 sequence is the one that lost the device before patch
0005, and the twelve-frame streaming run exposes reference corruption. Check
`journalctl -k` for NVRM Xid messages afterwards. Run the GPU tests with
synchronization validation; they are expected to report no messages:

```sh
VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation VK_KHRONOS_VALIDATION_VALIDATE_SYNC=1 \
  MOONSHINE_TEST_GPU=1 cargo test --release -p moonshine-core gpu -- --ignored --test-threads 1
```
