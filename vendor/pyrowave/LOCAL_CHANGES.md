# Local PyroWave patches

Base: https://github.com/Themaister/pyrowave, the revision recorded in
`../pyrowave-patches/UPSTREAM` (`a32b05e03d70826b19d4d11ff74fe166ed74371b`).
The files the standalone library build and its tests need (CMake, the C API and
codec sources, `shaders/`, `bitstream/`, `pkg-config/`, `tests/`, the Granite
checkout script) are copied with their MIT license. Metal, Android, evaluation
data and the development tools are left out. This directory is generated: it is
exactly that revision plus the numbered patches in `../pyrowave-patches/`, except
for `shaders/slangmosh.hpp` and `shaders/slangmosh_scaler.hpp`. These generated
headers are kept here only, and `../pyrowave-patches/GENERATED` ties them to
their sources ([Generated files](../README.md#generated-files)).

Granite is not vendored. The patched `checkout_granite.sh` clones Themaister's
Granite at the pinned commit (with Volk and Vulkan-Headers) and applies the
Granite patches in `patches/`; Nix fetches the same revisions and applies the
same files. Pyroshine builds the tree with `scripts/build-pyrowave.sh` and
`nix/pyrowave.nix`. Nightjar pins its own decoder build of the same upstream.

The series replaces the former `karsyboy/pyrowave` fork, whose own commits on
top of upstream it reproduces (patches 0001 to 0005, with the Granite and C API
fixes Pyroshine added later folded in), followed by mjc's encoder and decoder
work (0006 to 0009), with Pyroshine's fixes to it folded into the patch they
fix. Each patch is one topic; a later change to the same topic is folded into
its patch rather than added on top.

## Changes from upstream

| Patch | Change | Why |
| --- | --- | --- |
| `0001-decoder-validate-coefficient-packets.patch` | Validate every byte the GPU coefficient unpacker consumes before a packet is queued; reject a sequence header announcing more blocks than the frame holds; copy headers instead of dereferencing unaligned packet memory. The bitstream structures move to `pyrowave_bitstream.hpp`. | The unpacker trusts plane counts and significance bits inside a packet, so a malformed or truncated network packet could make it read past the payload. Clients decode packets from the network. |
| `0002-encoder-size-444-payload-buffer.patch` | The temporary payload buffer is twice as large for 4:4:4, computed in 64 bits. | It is written before rate control trims the frame and was sized for 4:2:0, while 4:4:4 carries twice the coefficient samples. |
| `0003-granite-scaler-overlays-sdr-output-and-rerunnable-patching.patch` | `checkout_granite.sh` restores Granite's pinned files, then applies `granite-sdr-normalization.patch`, `granite-scaler-overlay.patch` and `granite-sdr-reference-white-203.patch` inside Granite's checkout (`git apply -p2`); `shaders/slangmosh_scaler.hpp` is regenerated from the patched scaler. | PQ input converted for SDR output is normalized to SDR reference white instead of left in nits. Up to two premultiplied layers are composited 1:1 before any transfer function, for late cursor and Steam notification composition without re-rendering the scene. SDR white is 203 nits (BT.2408) between SDR and PQ, as Pyroshine's compositor and conventional converter use; upstream Granite uses 200. Applying from the PyroWave directory failed on a re-run (the 203-nit patch edits lines the normalization patch adds) and, inside another work tree (such as Pyroshine's `target/`), resolved the paths against that tree and left Granite unpatched. |
| `0004-c-api-1.1-color-metadata-overlays-completion.patch` | C API 1.1.0: `pyrowave_encoder_set_color_metadata`, `pyrowave_encoder_encode_gpu_scaled_overlay`/`_layers`, checked fence waits in every readback call, a failed scaled encode waits for its queued scaler work, `packetize` bounds checks, and a readback GPU stage. The scaled path writes the limited-range bit only for RGB input (not NV12 or P010). | Upstream always writes zero color fields in the sequence header. Pyroshine composites late layers through the scaler. Granite's fence wait reports nothing on failure, so without the checks a lost device looked like success and a failed frame could release a buffer the GPU still read (seen on an RX 9070 XT). NV12 and P010 are scaled without color conversion and keep their own range. Pyroshine accepts 1.1.0 for the existing output profiles. |
| `0005-tests-gpu-fixtures-and-stage-benchmark.patch` | CPU packet-validation CTest; GPU overlay and color-pipeline tests (`-DPYROWAVE_GPU_TESTS=ON`); cross-revision codec fixtures (`-DPYROWAVE_CROSS_CODEC_TESTS=ON`, see `tests/README.md`); `pyrowave-stage-bench`. The color-pipeline test shares one Vulkan instance and device across its cases. | Regression coverage for patches 0001 to 0004 and bitstream compatibility across builds. An instance per case reloads the driver each time, and NVIDIA's `libnvidia-tls` takes static TLS that glibc never reclaims: on an RTX 3080 the 27th instance failed ("cannot allocate memory in static TLS block"). |
| `0006-c-api-single-submit-scaled-encode.patch` | Record `pyrowave_encoder_encode_gpu_scaled_inner` scaler work and `pyrowave_encoder_encode_gpu_inner` wavelet encode + readback into a single command buffer and defer `pyrowave_device_wait_semaphore` until submit. | Halves per-frame `vkQueueSubmit` / `amdgpu_cs_ioctl` calls on the scaled encode path and removes the failure-path drain fence because error exits discard the unsubmitted command buffer without queuing GPU reads or leaking pending wait semaphores. |
| `0007-encoder-omit-debug-labels-by-default.patch` | Gate `Encoder::Impl`'s per-pass `snprintf` and `cmd.begin_region` / `cmd.end_region` debug-label markers behind `PYROWAVE_DEBUG_MARKERS`. | Eliminates ~60 `snprintf` and `vkCmd*DebugUtilsLabelEXT` calls per encoded frame in production builds while preserving GPU timestamp queries and bitstream output. |
| `0008-decoder-packed-wavelets-ssbo-uma-payloads-reusable-targets.patch` | Decoder: wavelet levels 0..3 packed as 2x2 quads in `RGBA16F`/`RGBA32F` images, packed dequantization only over active high-frequency 32x32 blocks, and subgroup-ballot block masks with LL-only fast paths in the packed iDWT, run with full subgroups of 16 to 128 lanes (ballot masks only when 12 or more lanes are guaranteed); no redundant `inverse_transform4x2()` apron barrier; a 32-bit SSBO dequantization fallback (`STORAGE_MODE=3`) with Apple/MoltenVK treated as SSBO-friendly; per-frame payload and offset rings in `BufferDomain::UMACachedCoherentPreferDevice` on integrated GPUs. C API: `pyrowave_decode_target_create`/`_destroy` and `pyrowave_decoder_decode_target` (exported, tested in `pyrowave_c_interop_test.cpp`); on Android, a process-wide `VkPipelineCache` seeded on device creation and saved (up to 16 MiB) on destroy when `pipelineBinaries` is unavailable. | Cuts decoder GPU time by 30–74% across tested integrated, discrete, mobile and MoltenVK GPUs with the same bitstream: on a UHD 730 a 1080p frame decodes in 2.0 instead of 3.3 ms (4:2:0) and 2.5 instead of 5.4 ms (4:4:4), on an RTX 3080 in 0.27 instead of 0.33 and 0.40 instead of 0.61 ms. Integrated GPUs skip staging copies and `COPY->COMPUTE` barriers; external command-buffer callers reuse output views; Android reconnects skip pipeline compilation. Without subgroup size control, Mesa ANV on a UHD 730 chose a width that broke the ballot masks (up to 22% error on HDR streams, 29% on small 4:4:4 frames); it now decodes v0.25 streams bit-exactly. The decode-target functions were added without raising the C API version. |
| `0009-encoder-fused-dwt-quant-rgb-level0-batched-rate-control.patch` | `shaders/dwt_quant.comp` quantizes high-frequency (and coarsest LL) subbands out of DWT shared memory, with LL-only `WaveletBuffers`; `shaders/dwt_quant_rgb.comp` and `Encoder::encode_rgb` fuse 1:1 RGB-to-YCbCr conversion (color transforms, dithering, narrow range, up to two late overlays) into DWT level 0 for Y and write Cb/Cr planes (half resolution for 4:2:0, full for 4:4:4) for `dwt_quant`; RDO buckets carry a 24-bit frame epoch so a frame clears 8 KiB instead of the 16–32 MiB table; `analyze_rdo` and `block_packing` each run one dispatch over band ranges precomputed into device UBOs; `num_planes` lives in `BlockMeta.code_word` and `block_stats` is plane-major; shader work (integer-shift error evaluation, zero-block early outs, packed reductions, per-subgroup packing atomics, register-packed sign planes, no redundant apron barrier); stats report `time_per_accumulation`. The RGB pass fetches source and overlay texels at full precision and blends and converts in fp32. | On a Radeon 760M the fused passes measured 4.51 to 3.24 ms per 4K 4:2:0 HDR frame (no ~55 MB/frame high-frequency wavelet round trip or 33.2 MB/frame Y plane, ~64 MiB less VRAM, 2 dispatches instead of 84–96), with decoded output bit-identical to the unfused encoder. 4:4:4 Cb/Cr level 0 stays in separate passes: fusing them into the RGB pass was slower on every GPU measured (4:4:4 DWT stage 0.378 vs 0.297 ms on an RX 9070 XT at 4K, 0.260 vs 0.205 ms on an RTX 3080 and 7.36 vs 5.30 ms on a UHD 730 at 1080p). `block_packing` keeps both `subgroupBarrier()` calls in uniform control flow (a per-subgroup early exit corrupted pictures on lavapipe). The batched band lookup clamps the previous-band index to `max(lo, 1u) - 1u`: with 0xffffffff on the unselected side, Mesa ANV on a UHD 730 placed band 0 wrongly and overshot every frame's budget. fp16 rounding before a BT.2020 to BT.709 conversion that cancels two large terms moved 8-bit Cb by up to 4 codes (0.0145 against 3/255 on an RTX 3080; now 0.0075), and fp32 overlay blending makes the overlay variant encode a plain picture bit-identically. |
| `0010-foundation-output-transfers.patch` | C API 1.1.1 accepts BT.709 and HLG output color spaces. Both the fused path and Granite scaler convert RGB to the selected transfer. HLG uses Foundation sequence code 1 and preserves the native coefficient layout. The color pipeline tests compare both paths with CPU references. | Qt V+ distinguishes BT.709 SDR, PQ and HLG. Other clients keep their existing color and header paths. |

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

A change to a Granite shader must regenerate `shaders/slangmosh_scaler.hpp`, and
a change to a shader in `shaders/` must regenerate `shaders/slangmosh.hpp`,
following [Generated files](../README.md#generated-files). `slangmosh` built
from the pinned Granite revision reproduces the committed headers byte for byte
from unchanged shaders. When the base moves, check that upstream did not change the C API 1.0
functions the patches build on, and check that Nightjar's pinned decoder still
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
