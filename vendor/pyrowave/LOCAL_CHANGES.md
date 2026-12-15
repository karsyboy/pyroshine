# Local PyroWave patches

Base: https://github.com/Themaister/pyrowave, the revision recorded in
`../pyrowave-patches/UPSTREAM` (`a32b05e03d70826b19d4d11ff74fe166ed74371b`).
The files the standalone library build and its tests need (CMake, the C API and
codec sources, `shaders/`, `bitstream/`, `pkg-config/`, `tests/`, the Granite
checkout script) are copied with their MIT license. Metal, Android, evaluation
data and the development tools are left out. This directory is generated: it is
exactly that revision plus the numbered patches in `../pyrowave-patches/`.

Granite is not vendored. The patched `checkout_granite.sh` clones Themaister's
Granite at the pinned commit (with Volk and Vulkan-Headers) and applies the
Granite patches in `patches/`; Nix fetches the same revisions and applies the
same files. Pyroshine builds the tree with `scripts/build-pyrowave.sh` and
`nix/pyrowave.nix`. Pyrolight builds its decoder from this directory at a
pinned Pyroshine commit.

The series replaces the former `karsyboy/pyrowave` fork, whose own commits on
top of upstream it reproduces (patches 0001 to 0005), plus the Granite patch
Pyroshine applied on top of the fork (0006) and local fixes/improvements (0007 to 0029).

## Changes from upstream

| Patch | Change | Why |
| --- | --- | --- |
| `0001-decoder-validate-coefficient-packets.patch` | Validate every byte the GPU coefficient unpacker consumes before a packet is queued; reject a sequence header announcing more blocks than the frame holds; copy headers instead of dereferencing unaligned packet memory. The bitstream structures move to `pyrowave_bitstream.hpp`. | The unpacker trusts plane counts and significance bits inside a packet, so a malformed or truncated network packet could make it read past the payload. Clients decode packets from the network. |
| `0002-encoder-size-444-payload-buffer.patch` | The temporary payload buffer is twice as large for 4:4:4, computed in 64 bits. | It is written before rate control trims the frame and was sized for 4:2:0, while 4:4:4 carries twice the coefficient samples. |
| `0003-granite-scaler-overlays-and-sdr-normalization.patch` | `checkout_granite.sh` applies `granite-sdr-normalization.patch` and `granite-scaler-overlay.patch`; `shaders/slangmosh_scaler.hpp` is regenerated from the patched scaler. | PQ input converted for SDR output is normalized to SDR reference white instead of left in nits. Up to two premultiplied layers are composited 1:1 before any transfer function, for late cursor and Steam notification composition without re-rendering the scene. |
| `0004-c-api-1.1-color-metadata-overlays-completion.patch` | C API 1.1.0: `pyrowave_encoder_set_color_metadata`, `pyrowave_encoder_encode_gpu_scaled_overlay`/`_layers`, checked fence waits in every readback call, a failed scaled encode waits for its queued scaler work, `packetize` bounds checks, and a readback GPU stage. | Upstream always writes zero color fields in the sequence header. Pyroshine composites late layers through the scaler. Granite's fence wait reports nothing on failure, so without the checks a lost device looked like success and a failed frame could release a buffer the GPU still read (seen on an RX 9070 XT). Pyroshine requires exactly 1.1.0. |
| `0005-tests-gpu-fixtures-and-stage-benchmark.patch` | CPU packet-validation CTest; GPU overlay and color-pipeline tests (`-DPYROWAVE_GPU_TESTS=ON`); cross-revision codec fixtures (`-DPYROWAVE_CROSS_CODEC_TESTS=ON`, see `tests/README.md`); `pyrowave-stage-bench`. | Regression coverage for patches 0001 to 0004 and bitstream compatibility across builds. |
| `0006-granite-bt2408-reference-white.patch` | Add `granite-sdr-reference-white-203.patch`, applied last: SDR white is 203 nits when converting between SDR and PQ. | BT.2408 reference white, which Pyroshine's compositor and conventional converter use; upstream Granite uses 200. Host code only, so `slangmosh_scaler.hpp` is unchanged. |
| `0007-c-api-p010-range-metadata.patch` | The scaled path writes the limited-range bit only for RGB input, now excluding P010 as well as NV12. | Both are scaled without color conversion and keep their own range; P010 arrived upstream after patch 0004. |
| `0008-granite-rerunnable-patching-in-nested-work-trees.patch` | `checkout_granite.sh` restores Granite's pinned files, then applies each Granite patch inside Granite's checkout (`git apply -p2`). | A re-run failed (the 203-nit patch edits lines the normalization patch adds, so a patched tree neither takes nor reverses it), and inside another work tree (`deps/PyroWave` in Pyrolight, Pyroshine's `target/`) `git apply` resolved the paths against that tree and skipped them, leaving Granite unpatched. |
| `0009-c-api-single-submit-scaled-encode.patch` | Record `pyrowave_encoder_encode_gpu_scaled_inner` scaler work and `pyrowave_encoder_encode_gpu_inner` wavelet encode + readback into a single command buffer and defer `pyrowave_device_wait_semaphore` until submit. | Halves per-frame `vkQueueSubmit` / `amdgpu_cs_ioctl` calls on the scaled encode path and removes the failure-path drain fence because error exits discard the unsubmitted command buffer without queuing GPU reads or leaking pending wait semaphores. |
| `0010-encoder-omit-debug-labels-by-default.patch` | Gate `Encoder::Impl`'s per-pass `snprintf` and `cmd.begin_region` / `cmd.end_region` debug-label markers behind `PYROWAVE_DEBUG_MARKERS`. | Eliminates ~60 `snprintf` and `vkCmd*DebugUtilsLabelEXT` calls per encoded frame in production builds while preserving GPU timestamp queries and bitstream output. |
| `0011-decoder-remove-redundant-idwt-apron-barrier.patch` | Drop the redundant shared-memory barrier in `inverse_transform4x2()` and merge the adjacent `active_lane` blocks in `shaders/idwt.comp`. | Apron source rows and transposed destination rows are disjoint, and `inverse_transform8x2()`'s barrier already finished reading those columns. |
| `0012-decoder-ssbo32-payload-and-apple-moltenvk.patch` | Add a 32-bit SSBO dequantization fallback (`STORAGE_MODE=3`) for SSBO-friendly GPUs without `storageBuffer8BitAccess` and include Apple/MoltenVK in the SSBO-friendly vendor set. | Enables SSBO payload decoding (and UMA direct uploads) on Apple Silicon and Vulkan 1.1 NVIDIA/AMD/Intel GPUs without forcing linear textures. |
| `0013-decoder-uma-direct-payload-uploads.patch` | Allocate per-frame payload and offset ring buffers in `BufferDomain::UMACachedCoherentPreferDevice` on integrated GPUs using SSBO payloads so `decode_packet()` writes directly into mapped GPU memory. | Avoids per-frame CPU staging copies and `COPY->COMPUTE` barriers on integrated GPUs while preserving packet validation and leaving discrete GPUs on staging uploads. |
| `0014-c-api-android-pipeline-cache-reuse.patch` | Under `#ifdef __ANDROID__`, seed Granite's `VkPipelineCache` from a process-wide buffer and save it back (up to 16 MiB) on device destroy when `pipelineBinaries` is unavailable. | Avoids recompiling Vulkan pipelines on stream reconnects on Android builds where Granite's filesystem pipeline cache is disabled. |
| `0015-c-api-reusable-decode-targets.patch` | Add `pyrowave_decode_target`, `pyrowave_decode_target_create`, `pyrowave_decode_target_destroy`, and `pyrowave_decoder_decode_target` (exported in `pyrowave-shared.def`) and test target reuse in `pyrowave_c_interop_test.cpp`. | Lets external command-buffer callers wrap output plane sets once and reuse their image views across decoded frames. |
| `0016-decoder-packed-2x2-wavelets-sparse-idwt.patch` | Pack compute-decoder wavelet levels 0..3 as 2x2 spatial quads in `RGBA16F`/`RGBA32F` images, dispatch packed dequantization only over active high-frequency 32x32 blocks, and use subgroup-ballot block masks with static and per-workgroup LL-only fast paths in packed iDWT. | Cuts decoder GPU time by 30–74% across tested integrated, discrete, mobile, and MoltenVK GPUs while keeping bitstream compatibility. |
| `0017-encoder-fuse-dwt-quant-and-ll-only-wavelets.patch` | Add `shaders/dwt_quant.comp` to quantize high-frequency (and coarsest LL) subbands directly out of DWT shared memory with subgroup-aggregated `payload_data.counter` atomics, and add optional LL-only `WaveletBuffers` allocation (`ll_only = true` in the C API encoder). | Eliminates ~55 MB/frame of 4K high-frequency wavelet image writes and reads, all 42 standalone quantization dispatches, and ~47 MiB of encoder device VRAM while staying bit-for-bit identical to unfused DWT + quant. |
| `0018-encoder-fuse-1to1-rgb-into-dwt-level0.patch` | Add `shaders/dwt_quant_rgb.comp` and `Encoder::encode_rgb` to fuse 1:1 RGB-to-YCbCr conversion (including color transforms, dithering, narrow range, and 0–2 late overlays) directly into DWT Level 0 Y while writing only Cb/Cr planes and lazily allocating `scaler_planes[0]` for the `VideoScaler` fallback. | Eliminates the `VideoScaler::rescale` pass and the 33.2 MB/frame 4K Y intermediate plane round-trip (plus ~16.6 MiB VRAM) on native-resolution RGB streams while preserving Pyrolight bitstream compatibility across all 288 cross-codec matrix cases. |
| `0019-encoder-fuse-444-chroma-into-dwt-level0.patch` | Add a `FUSE_CHROMA_444` variant to `shaders/dwt_quant_rgb.comp` using `shared_chroma[2][20][40]` and a non-unrolled `comp = 0..2` loop so 1:1 4:4:4 RGB streams run Level-0 Y, Cb, and Cr DWT+Quant directly from shared memory, writing only `component_ll_views[0..2][0]`, and lazily allocate `scaler_planes[1..2]` for 4:4:4 only on the `VideoScaler` fallback. | Eliminates the remaining 66.4 MB/frame 4K full-res Cb/Cr round-trip, two 4K dispatches, a barrier, and ~33.2 MiB device VRAM on 1:1 4:4:4 RGB streams while leaving the 4:2:0 variant's LDS footprint and output unchanged. |
| `0020-encoder-frame-tagged-rdo-and-shader-opts.patch` | Version-tag `RDOperation` entries in `bucket_buffer` with a 24-bit monotonic frame epoch so per-frame clears zero only the 8 KiB header and bucket totals instead of the full 16–32 MiB RDO table, and optimize `dwt_quant.comp`, `dwt_quant_rgb.comp`, `analyze_rate_control.comp`, and `block_packing.comp` (integer shift error evaluation, zero-block early outs, VGPR reduction, packed clustered reductions, subgroup-aggregated packing atomics, and register-packed sign-plane writes). | Eliminates 16 MiB (4:2:0) or 32 MiB (4:4:4) per-frame `vkCmdFillBuffer` traffic and cuts encoder wall-clock GPU time by ~0.51 ms at 4K 4:2:0 HDR and ~1.02 ms at 4K 4:4:4 HDR on Radeon 760M with bit-identical decoded output. |
| `0021-encoder-batch-analyze-packing-dispatches-and-pad-chroma-lds.patch` | Precompute per-band workgroup ranges and metadata strides into static device UBOs (`analyze_band_ubo`, `packing_band_ubo`) so `analyze_rdo` and `block_packing` each run in one batched dispatch (with a transient UBO fallback for explicit `quant_scale`), and pad `shared_chroma` in `dwt_quant_rgb.comp` from 40 to 41 columns. | Replaces 84 (4:2:0) or 96 (4:4:4) per-frame Vulkan dispatches and push-constant updates with 2 dispatches, removes 8-way LDS bank conflicts on 4:4:4 vertical chroma loads, and preserves bit-identical decoded output. |
| `0022-encoder-remove-redundant-apron-barrier-and-fix-stage-timings.patch` | Remove the redundant shared-memory barrier inside `forward_transform4x2` in `shaders/dwt_quant.comp` and `shaders/dwt_quant_rgb.comp` (merging the adjacent `active_lane` blocks), factor duplicate `pow(y, vec3(m1))` in `dwt_quant_rgb.comp`'s PQ OETF, and report `time_per_accumulation` in `pyrowave_device_report_performance_stats`. | Cuts 4K DWT GPU time by ~0.10–0.27 ms on Radeon 760M with bit-identical decoded output and prevents per-frame `pyrowave_image_destroy()` frame-context pumps from halving reported GPU stage timings. |
| `0023-encoder-soa-block-stats-meta-planes-and-paired-444-hh.patch` | Pack `num_planes` into bits 24..31 of `BlockMeta.code_word`, lay out `block_stats` as a plane-major structure of arrays (`15 * block_count_8x8` `QuantStats`) so zero blocks skip `block_stats` writes/reads and active blocks read/write coalesced planes, skip `block_stats` reads for zeroed blocks and dead `sign_plane` reads in `block_packing.comp`, and pair 4:4:4 `Y HH0` (wave 1) with `Cb HH0` (wave 0) in `dwt_quant_rgb.comp`. | Cuts 4K wall-clock encode time on Radeon 760M by ~0.65–0.74 ms at 4:2:0 (`Packing` −59–62%, `Analyze` −32–36%) and ~1.25–1.32 ms at 4:4:4 (`Packing` −73–75%, `Analyze` −37–48%, `DWT` −10%) with bit-identical decoded output on Radeon 760M and RX 5700 XT. |
| `0024-encoder-remove-block-packing-subgroup-early-exit.patch` | Remove the `sg_total_words == 0` early return that 0020 added to `shaders/block_packing.comp`, so every subgroup reaches both `subgroupBarrier()` calls. | Lanes of a subgroup with no payload have zero plane and sign bytes, so the exit saved no meaningful work, while the encoder produced corrupted pictures with it on lavapipe (16-wide subgroups). The bitstream is byte-identical with and without it on RADV with 32- and 64-wide subgroups. |
| `0025-encoder-keep-batched-band-lookup-index-in-range.patch` | Clamp the previous-band index in the batched band lookup of `shaders/analyze_rate_control.comp` and `shaders/block_packing.comp` to `max(lo, 1u) - 1u`. | For band 0 the index was 0xffffffff on the side of the select that is not taken; on an Intel UHD 730 (Mesa ANV) the analyze pass then placed band 0 wrongly and frames overshot their byte budget. RADV and NVIDIA were unaffected. |
| `0026-decoder-run-packed-idwt-with-16-lane-subgroups.patch` | Run the packed iDWT with full subgroups of 16 to 128 lanes where subgroup size control allows, and use its ballot block masks only when 12 or more lanes are guaranteed (scalar masks otherwise, without consulting `gl_SubgroupSize`). | The iDWT ran without size control, and on an Intel UHD 730 (Mesa ANV) the driver's chosen width broke the masks of patch 0016: up to 22% error on HDR streams and 29% on small 4:4:4 frames. It now decodes v0.25 streams bit-exactly. |
| `0027-encoder-encode-444-chroma-level-0-in-separate-passes.patch` | Undo 0019: the RGB pass writes full-resolution Cb/Cr planes for 4:4:4 again and `dwt_quant` runs their level 0; the `FUSE_CHROMA_444` variant and its per-component UBO arrays are removed. | The fused shader was slower than separate passes on every GPU measured; 4:4:4 DWT stage 0.378 to 0.297 ms on an RX 9070 XT at 4K, 0.260 to 0.205 ms on an RTX 3080 and 7.36 to 5.30 ms on an Intel UHD 730 at 1080p, where it made 4:4:4 encoding slower than v0.25. 4:2:0 is unchanged. |
| `0028-tests-share-one-vulkan-instance-across-colour-pipeline-cases.patch` | `pyrowave-color-pipeline-test` creates one Vulkan instance and device for all cases; each case still creates and destroys its own PyroWave device, encoder and decoder. | Creating an instance per case reloads the driver each time, and NVIDIA's `libnvidia-tls` takes static TLS that glibc never reclaims: on an RTX 3080 the 27th instance failed ("cannot allocate memory in static TLS block") and the test aborted before its last cases. |
| `0029-encoder-convert-rgb-input-in-fp32-in-the-fused-rgb-pass.patch` | `shaders/dwt_quant_rgb.comp` fetches the source and overlay texels at full precision and keeps overlay blending and the transfer and primary conversion in fp32. | Converting BT.2020 to BT.709 primaries can cancel two large terms, and fp16 rounding of the PQ code or the decoded nits then moved 8-bit Cb by up to 4 codes: the PQ to SDR 4:4:4 case failed on an RTX 3080 (0.0145 against 3/255; now 0.0075). Blending overlays in fp32 also makes the overlay variant encode a plain picture bit-identically to the plain shader. DWT time is unchanged on the RX 9070 XT. |

Candidates for upstream: 0001, 0002 and the checked-completion part of 0004 fix
upstream defects with no API change. The color-metadata setter fills fields the
bitstream specification already defines. The overlay layers and the Granite
patches are Pyroshine features that upstream may not want. Drop a patch once
upstream provides its behavior; when only the overlay and Granite patches
remain, the series is still needed, because Pyroshine's late composition uses
them.

## Updating

Never edit this directory by hand. Follow the shared
[maintenance workflow](../README.md) for patch creation, upstream review,
regeneration and drift checks.

```sh
scripts/vendor-pyrowave.sh
scripts/vendor-pyrowave.sh --check
scripts/vendor-pyrowave.sh --test
```

A patch that changes a Granite shader must regenerate `shaders/slangmosh_scaler.hpp`
with `slangmosh` (see `slangmosh.sh`) in the same patch, and a patch that changes
a shader in `shaders/` regenerates `shaders/slangmosh.hpp` the same way. Build
`slangmosh` from the pinned Granite revision: it then reproduces the committed
header byte for byte from unchanged shaders. When the base moves, start from
upstream's regenerated copy, check that upstream did not change the C API 1.0
functions the patches build on, and check that Pyrolight's pinned decoder still
accepts the bitstream.

## Validation

`scripts/vendor-pyrowave.sh --test` builds the tree with
`scripts/build-pyrowave.sh` and runs the CPU packet-validation test. GPU checks
reuse the copy that script prepares (with Granite checked out and patched), so
the generated tree stays clean:

```sh
scripts/build-pyrowave.sh /tmp/pw /tmp/pw/install
cmake -S /tmp/pw/src -B /tmp/pw/gpu -DCMAKE_BUILD_TYPE=Release \
  -DPYROWAVE_GPU_TESTS=ON -DPYROWAVE_CROSS_CODEC_TESTS=ON
cmake --build /tmp/pw/gpu --parallel
(cd /tmp/pw/gpu && ctest --output-on-failure && ./pyrowave-c-test && ./pyrowave-c-interop-test)
```

`pyrowave-cross-codec-test` decodes `tests/fixtures/` and encodes and decodes
across a previous build, which confirms that the bitstream stays compatible.
Pyroshine's FFI load test (`ffi_loads_pinned_api`) checks the installed library;
the stream checks are in [PyroWave](../../docs/PYROWAVE.md).
