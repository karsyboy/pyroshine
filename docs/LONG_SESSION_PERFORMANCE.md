# Long-session streaming diagnostics

Use this guide to distinguish capture, encoder, transport and runtime stalls.
Capture admission is described in [the pipeline guide](PIPELINE_OPTIMIZATION.md).

## Collect comparable evidence

Record server/client revisions, GPU/driver, codec, chroma/HDR, resolution/FPS,
requested bitrate, capture mode, scene/workload and elapsed session time. Compare
stable windows at the same delivered frame rate; requested bitrate and GPU
utilization alone are not comparable measures of work.

The packaged systemd service sets `MOONSHINE_LOG=moonshine=info`. Direct server
launches otherwise default to `error`; use `MOONSHINE_LOG=info` for these summaries.
With `[stream.video] log_stats = true` (default), active sessions report
five-second windows. Setting it false disables summary accumulation and process
sampling, but preserves benchmark `FrameStats`, operational warnings/errors and
`log_frame_spikes`. See [configuration](CONFIGURATION.md#streamvideo).

```sh
journalctl -u "pyroshine@$USER" --since '30 minutes ago' -o short-iso --no-pager
journalctl -t '<application title>' --since '30 minutes ago' -o short-iso --no-pager
journalctl -k --since '30 minutes ago' --no-pager
```

Protect pairing credentials and other private data before sharing logs.

## Read the samples

| Message | Useful evidence |
| --- | --- |
| `Video runtime health` | CPU (100% = one core), open fds, resident KiB, packet occupancy and independent timer lateness; unavailable values are `None` |
| `Video capture resources` | Capture path/age, dirty state, busy/held buffers, releases, retired pools, admission/rejection and GLES timing counters; `render_fence_handoffs` counts composited captures handed to the encoder with their render fence; `render_fence_wait_us_per_composited_capture` and `render_fence_wait_max_us` are how long the compositor thread (input and presentation included) waited for renders whose fence could not be exported |
| `Video pipeline summary` | Completed FPS, average and maximum stage timings (the dashboard shows each stage's median and 95th percentile), stale drops, in-flight/packet occupancy, requested and effective FEC percentage with frames whose layout carried less, PyroWave frame-credit waits (`credit_waits`, `credit_wait_us`: capture withheld while the sender held every credit) and `import_cache`: PyroWave images kept because their GPU work may not have finished, normally 0. The field keeps its name for existing log readers; there is no cache |
| `Video direct-export rejections` | First blocking reason for direct eligibility, counted per attempt |
| `PyroWave DMA-BUF import summary` | Per-frame import count and any imports retained after an unknown-completion error |
| `PyroWave GPU timestamps …` | Exclusive GPU-stage costs, separately from wall-clock encode waits |
| `Video transport summary` | GSO/fallback sends, `would_block_events`, rebases, `late_frames` (sent after their whole pacing window elapsed), send duration, pacing lateness, queue occupancy and throughput |

Accumulators reset per window; `/proc` sampling is independent and occurs once
per five seconds, not per frame/packet. TRACE transport logs are detailed and
per-frame; enable them only for a bounded diagnostic capture.

`encode_wait_us` includes conventional consumer queue time, not just shader
execution. Conventional `channel_send_us` measures enqueue time; PyroWave waits
for actual send completion. Paced sends consume part of the frame interval,
so long send duration alone does not prove congestion. Compare `WouldBlock`,
rebases, queue occupancy and lateness. Missing completion samples can reflect a
static scene; inspect independent runtime ticks and capture state as well.

See [benchmark interpretation](BENCHMARKING.md#gpu-cost-and-admission-diagnostics)
for GPU timestamp, composition and encoded/UDP/Ethernet measurement boundaries.

## Narrow the cause

| Signature | Investigate |
| --- | --- |
| FPS falls, captures age, encoding timings stay stable | Game frame cadence, demand, scene changes and buffer release/flush progress |
| Client FPS steady but motion stutters | `Video capture cadence`: interval spread, deferred/superseded slots and captures covering 0 or 2+ commits |
| Clean scene, completed buffers still held, client stops committing | Release-before-static-gate ordering; a swapchain-starved client cannot dirty the scene |
| Import/conversion latency or fd/retained-import counts grow | Partial allocation cleanup of either importer or `SourceAccess::Unknown` retention |
| Submit/encode wait grows with in-flight/consumer occupancy | GPU contention, encoder progress, device loss or overflow |
| Packetization grows | Shard counts and FEC layout/policy |
| `WouldBlock`, rebases, packet occupancy or send lateness grow | Socket readiness, link/receiver capacity and pacing |
| CPU approaches one core, runtime ticks are late, multiple stages stall | Worker starvation, especially raw-I/O retry loops |

Raw sends bypass Tokio. After `WouldBlock`, video waits in `poll(POLLOUT)` on its
own `video-tx` thread, which pauses for 100 µs when a writable socket still has
no room for a GSO send. Audio and control sends on the runtime must retry
through Tokio `async_io(WRITABLE, ...)` (`ReadableUdpSocket::async_write_io`) so
repeated failures clear cached readiness; awaiting `writable()` alone can spin.
Preserve the successful raw fast path and the interruption/fallback behavior in
`stream/video/transport/gso_socket.rs`.

## Resource lifetimes

Retention during blocked GPU work is not automatically a leak. Check progress
and counts together before weakening ownership or synchronization.

| Resource | Bound/release contract |
| --- | --- |
| Capture handoff | Capacity one and one generation-tagged credit; old epochs cannot replenish demand |
| Conventional encode/consumer | Bounded in-flight admission and consumer channel; guards release counts on errors |
| Packet channel | Bounded, awaited sends; PyroWave waits for actual send completion |
| Held scanout buffers | Release completed holds and flush events before static skipping; retain buffers still read by GPU |
| Retired compositor pools | Drop only after all slots are consumed; output changes can retire pools |
| Conventional imports | One per conversion, with its views; dropped once the conversion completed (implicit sync would otherwise tie encodes to the game's rendering) |
| PyroWave imports | One per encode submission (source and DMA-BUF overlays), dropped once the encode fence signals so idle swapchain buffers are not kept in the Vulkan device's BO list; retained until teardown only on `SourceAccess::Unknown` |
| Partial Vulkan imports | Owned fd/image/memory guards clean up failures; transfer fd ownership only on successful import |
| FEC and diagnostics | Bounded policy/cache keys and windowed samples, not histories indexed by frame number |

Presentation timing is an inactive boundary: the compositor ignores
`SetPresentTime` and produces no `past_present_timing` events. Before enabling
that path, verify query consumption, count-only calls and `VK_INCOMPLETE`
retention semantics; current smoke tests do not establish live timing behavior.

## Long-run acceptance

1. Install the intended build and identify which server and PyroWave library
   are loaded. Restart applications after updating their runtime dependencies.
2. Reproduce the actual game/scene at the requested mode for long enough to cover
   the reported degradation. Keep periodic stage/resource/transport summaries.
3. Compare early and late windows: delivered FPS/latency, imports/fds/RSS, held
   buffers, queue occupancy, pacing and runtime lateness. Check kernel GPU errors.
4. Exercise static scenes, cursor/Steam overlays and direct/composited transitions,
   then [reconnect with changed and unchanged modes](reconnect-validation.md).
5. Stop/cancel and confirm resource/task cleanup; launch a new session afterward.

Use the [GPU matrix](PYROWAVE.md#validation-matrix), [benchmarks](BENCHMARKING.md)
and [compositor checks](COMPOSITOR.md#validation-and-runtime-checks) as appropriate.
Report duration, tested hardware/clients and unperformed scenarios. Short cube
runs, loopback UDP and stable resource counts cannot prove a game's symptom is
resolved or that a physical link sustains the configured bitrate.
