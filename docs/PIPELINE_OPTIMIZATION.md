# Capture and encode pipeline

This guide describes current admission, ownership and performance constraints.
For the system context see [ARCHITECTURE.md](ARCHITECTURE.md).

## Capture admission and presentation

`capture/admission.rs` provides receiver-driven demand, one owned credit and
one handoff slot. The receiver requests a capture only when useful; the compositor
claims the credit before direct export, fd duplication, scene-element construction
or GLES rendering. Without demand it retains dirty state and skips capture work.

| Consumer | When demand is useful | When admission ends |
| --- | --- | --- |
| PyroWave | Fewer than two useful frames outstanding, including paced network work | The frame's encode (readback) completing |
| Conventional codec | Fewer than two useful frames outstanding, including network work | Final socket submission, transport failure, epoch discard or cancellation |

For both, a useful-work credit is held from admission through final socket
submission, transport failure, epoch discard or cancellation; demand is raised
only below the bound. The source buffer's `consumed` flag is independent. It
releases the DMA-BUF only after GPU reads finish, before paced network sending
completes. RAII releases admission and credits on early returns/errors.
Timeouts revoke unclaimed demand, not a capture already rendering.

Epoch changes drain queued frames and reject racing old sends/receives. An old
credit's completion cannot replenish the new generation. Receiver disconnect is
terminal. The capacity-one handoff slot is not another admission credit.

The refresh timer is the only capture clock. Each absolute refresh deadline
offers at most one capture, taken before that slot's frame callbacks; a late
wakeup skips whole slots without rebasing the phase or bursting. Reconnects,
epoch resets and codec changes keep this grid; only a refresh-rate change alters
its interval. If admission has no credit at the tick, the slot is deferred.
Demand wakes calloop through a coalesced ping and may complete that deferred
slot only while no client has committed since the tick, i.e. with the scene as
of the deadline. Demand never opens a slot, so a consumer's completion time
cannot become a second sampling clock that captures content rendered in
response to the slot's own callbacks. The next tick discards a slot still
waiting. The refresh timer still dispatches Wayland, services input, releases
buffers and sends frame callbacks even while capture is blocked. Demand wakeups
do not increase callback cadence or resolve presentation feedback; skipped
presentation feedback is discarded, not reported as presented.

## Capture pacing and source timing

Fixed pacing above serves every client by default. It samples whatever was
latched at each refresh deadline, which quantizes an application that does not
run at exactly the stream rate onto the refresh grid: a 90 FPS game on a
120 FPS stream is delivered as a mix of 8.3 and 16.7 ms intervals, and a
vsync'd game that cannot sustain the refresh rate waits for whole ticks.

A client presenting on a VRR display paces playback itself from RTP timestamps
and asks for presentation-driven capture with `clientVrrRequested=1` on
`/launch` or `/resume`. The request belongs to that authorization generation:
`[compositor] vrr_capture = "auto"` allows that request to select
presentation-driven capture in Game Mode. A paired Qt V+ client using
Foundation compatibility also gets this cadence when it omits the request,
as Foundation Sunshine enables it on the host. With the global setting off,
an explicit opt-out, or an ordinary client that omits the request, the
compositor uses the fixed clock. The host retains the original
request for launch environment variables and diagnostics. The server
capture mode and the physical display's refresh are measured separately.

A pacing change alone reconfigures the compositor on the fast reconnect path.
Reapplying variable pacing clears its limiter, source timestamp and any
scheduled or credit-deferred flip, including on an identical-mode resume.
This lets the new consumer capture the current scene with fresh timing.

With VRR pacing a *flip* is one capture opportunity followed by frame
callbacks and presentation feedback, like a variable-refresh panel whose
maximum refresh is the stream rate:

- A commit that latches a new (or removed) buffer anywhere in a surface tree
  requests a flip, run from a calloop idle callback after the current dispatch.
  Frame-callback-only and subsurface-state commits do not: they would capture
  the old scene and spend the rate on it.
- A credit limiter (`capture::PresentationLimiter`) keeps flips at or below
  the negotiated rate on average. A long interval earns at most one interval of
  credit for a following short one, so uneven but correctly averaged sources
  keep their timing; oversupply is coalesced at the rate; a gap of two
  intervals is a stall that cannot start a catch-up burst. A postponed flip
  fires from a one-shot timer.
- Without a consumer credit a flip still sends its frame callbacks; demand
  then captures the newest scene. Admission credits, the pre-encode drop and
  in-flight bounds are unchanged, so a fast game never raises encode or send
  rates beyond the stream rate.
- The refresh timer becomes an idle heartbeat: it flips only after a full
  interval without one (cursor movement, keepalive, idle callbacks) and never
  consumes limiter credit. When the application's next frame is due within
  three quarters of an interval, judged by the time between its last two, the
  heartbeat sends its callbacks but leaves the capture to that frame: a moving
  drawn cursor otherwise made it capture just before every frame of a game a
  little slower than the stream.

Every exported frame carries its content time (`ExportedFrame::source_time`):
the sampled refresh deadline under fixed pacing; under VRR pacing the latch
time of the newest captured buffer, or the flip time when the limiter held the
flip (the content is then sampled at the flip). The video stream derives the
90 kHz RTP timestamp from it relative to the client epoch (`video::rtp_clock`),
as Sunshine and GameStream do, and shares that origin with the control stream for
the client's [statistics overlay](CLIENT_INTEGRATION.md#statistics-overlay). Timestamps are strictly increasing, never zero,
wrap at 32 bits, and restart near zero when a reconnecting client starts a new
epoch; replays of the last frame (static-scene IDR, PyroWave resend) are stamped
when they are sent. Moonlight clients use RTP only as frame PTS; loss detection
uses sequence and frame numbers. Do not derive RTP from a frame counter and the
negotiated FPS: that claims one period per sent frame, so RTP time would run
faster than real time whenever captures are skipped.

With `log_stats`, the five-second `Video capture cadence` summary reports
capture spacing (min/p50/p95/p99/max), lateness against the sampled deadline,
refresh versus deferred-slot captures, deferred/superseded/expired slots and how
many client surface commits each capture covered. Average FPS cannot reveal
uneven sampling: steady 120 FPS with captures covering 0 or 2+ commits means
repeated or never-captured application frames. Cursor and overlay surfaces also
commit, so these counts bound rather than equal game-frame repeats/skips; the
`game_*` fields count the actual focused application surface and report when its
commits land after the refresh deadline. A game paced by frame callbacks covers
one commit per capture and commits shortly after each tick.
`same_slot_captures` must stay zero. Under VRR pacing `capture_pacing="vrr"`,
captures are counted as `presentation_captures`, `heartbeat_captures` and
`pending_captures`; lateness is measured from the flip request,
`content_age_*` from the content's latch time to its capture (from the flip when
the limiter held it), `limited_flips`
counts flips the rate limiter postponed and `pending_flips` flips that waited
for a consumer credit.

`latch_to_capture_*` is the time the application's newest frame lay finished
before the capture that took it. `content_age_*` does not show that wait: fixed
pacing stamps content with the refresh deadline, and a held VRR flip with the
flip. A game paced by frame callbacks waits for the interval minus its render
time.

### Late frame callbacks

A game paced by frame callbacks normally gets them right after a capture. A game
with time to spare then has its frame ready long before the next capture, with
input read that much too early. With
[`[compositor] late_frame_callbacks`](CONFIGURATION.md#compositor) (off by
default) the focused game's callbacks go out later in the slot, so that its
frame latches shortly before the next capture. The capture clock does not
change, a capture still precedes its slot's callbacks, and other windows, cursor
callbacks and presentation feedback keep their timing.

`state/callback_delay.rs` decides:

- The callbacks wait until the next capture opportunity minus the longest
  callback-to-latch time, an eighth of the interval and 1 ms, and at most three
  quarters of an interval. The longest time is that of the whole proving run
  below and at least as long again, so a long frame that returns within a run is
  always allowed for.
- They wait only after a run of 120 frames in time. The first capture the game
  misses returns to immediate callbacks. If its frame then arrives late, the run
  needed for the next try doubles, up to 1920 frames; if the game drew nothing
  for a while (over 250 ms: a pause, a loading screen), it does not.
- Under VRR pacing a frame counts as in time when the rate limiter or the
  phase-locked grid held its flip, so a game slower than the stream always gets
  immediate callbacks, and another window's flip counts for nothing. The next
  opportunity is then the limiter's or the grid's, so a phase-locked game stays
  on the grid.
- Another focused window or pacing starts from nothing, and nothing waits while
  no client receives the stream.

A game that renders ahead (FIFO presentation with a queued frame) still has a
whole interval for each frame. One that starts to render at the callback has only
the reserved time, so a long frame it did not show during its run can miss its
capture. With `MOONSHINE_LOG=debug` the compositor logs when it starts to hold
callbacks back and when a late frame ends it. Judge a game by
`latch_to_capture_*` together with the benchmark's `missed_frame_slots`: a slot
without a new frame is usually not captured at all, so
`captures_without_new_game_commit` counts a miss only when something else, such
as a moving cursor, changed the picture.

### Display phase lock

The host and a client on a fixed-refresh display run on
separate clocks, so the moment a frame becomes ready on the client drifts
against the client's refresh: each frame waits anywhere from nothing to a whole
refresh to be shown, and one that lands at the latch is shown late or replaced.
Nightjar measures each shown frame's slack (ready to the next latch) and, when
DESCRIBE lists `a=x-rl-control:0x5530`, sends a phase lock report on the
control stream about twice a second: the slack's 10th percentile (the lead), its
10th-to-90th percentile spread and the client's refresh period.

`capture::phase_lock::PhaseLock` turns reports into the refresh timer's
interval, so the whole capture grid (frame callbacks included, so a game paced
by them follows) moves; RTP timestamps still come from the sampled deadlines.

- The interval follows the client's refresh period, or a whole multiple of it
  (60 FPS on 120 Hz), when that is within 2 % of the stream's own interval; a
  59.94 Hz display is followed at 59.94. Other pairs (50 Hz, or a stream faster
  than the display) are not locked.
- Each report replaces the phase shift still to apply with a quarter of the
  lead's error against its target (a client's windows move together by a
  millisecond or more on a busy desktop; correcting more passes that on): 1.5 ms, or a quarter of a wide spread, at most a
  third of the refresh. One report moves the phase at most 2 ms (a quarter of a
  refresh on faster displays), applied at most 0.25 ms per frame.
- A rate trim of 1/32 of the per-frame error per report absorbs the clocks'
  rate difference (bounded to 0.5 %). It learns only within a quarter refresh of
  the target, so the initial pull-in does not wind it up.
- A report whose spread exceeds half a refresh holds the phase.
- Under VRR pacing the same intervals form a grid of flip slots, which takes
  the rate limiter's place while the lock holds. A flip requested before its
  slot waits for it (counted in `limited_flips`); one requested after it goes
  out at once, so a source slower than the stream never waits. The idle
  heartbeat also waits for the slot, so its frame callbacks keep a game paced
  by them on the grid. This serves Nightjar's split screen with VRR: the side
  beside the presenting one is shown at that side's presents and reports
  against them.
- The lock ends, and the timer returns to its own interval, on the client's
  release, on a detach, after 3 s without a report, when the stream rate or
  capture pacing changes, and with the session.

Phase lock is Game Mode only: Desktop Mode frames follow the desktop's clock,
so DESCRIBE does not offer it there. The compositor logs
`Display phase lock engaged` and `released` at info, and each report (lead,
error, shift, trim, interval) at debug under
`moonshine_core::session::compositor::state::pacing`; `capture_interval_*` in
the cadence summary shows the moved grid.

Completed scanout holds must be released and resulting Wayland events flushed
before static-screen skipping. A clean screen can mean the game is waiting for
its swapchain buffers, not that client lifecycle work is unnecessary.

Work no capture depends on runs after the capture and its callbacks, on every
tick: freeing destroyed buffers from the GLES cache, releasing idle capture
slots, reading timer queries and writing the `log_stats` summaries. The buffer
counts in those summaries therefore include the capture just taken.

## Direct export and composition

Direct export requires complete-scene eligibility from
[COMPOSITOR.md](COMPOSITOR.md#scene-and-input-decisions). Visible cursors, overlays,
scaling and other scene content can require GLES composition. Rejection diagnostics
record the first blocking condition with fixed counters, avoiding per-frame strings.
Each exported frame also carries that condition and its path in a copyable
`CaptureOrigin` through `FrameStats`, which management telemetry summarizes as the
**Home** page's **Capture path**.
Direct export also needs an RGB buffer the encoders sample (8-bit, 10-bit or
FP16, either channel order) with a modifier their Vulkan device imports; a
modifier with several memory planes, such as AMD DCC, needs all of them in one
buffer
([capture buffers](COMPOSITOR.md#ownership-and-frame-handoff)); anything else,
such as a video player's NV12 surface, is composited (`direct_reject_format`).

Composition submits GLES and hands the frame to the encoder at once with the
render's completion fence as a `sync_file` (`ExportedFrame::ready`); the
encoder waits for it, at most 5 s, before it reads the buffer, and the slot
stays owned until then. The conventional pipeline imports the buffer and takes
its input slot during that wait; it submits nothing before the fence signals.
PyroWave imports the fence as a binary semaphore and
submits its encode at once, so the GPU does the waiting and the encode stands
right behind the render in the queue instead of joining it, after a CPU wake,
behind whatever the game submitted meanwhile. It checks the 5 s bound after the
submission: a render that never finishes ends the stream, and everything
submitted with that encode is kept until the process ends (`crate::kept`). A
driver that refuses the fence falls back to the CPU wait, and `encode_wait`
starts when the render finished in both cases. The compositor thread, which also dispatches input and
frame callbacks, no longer waits: behind a GPU-bound 4K game that wait averaged
10.7 ms (up to 14.6 ms) per composited capture on an RX 9070 XT. The frame
callbacks and presentation feedback of that capture are sent when the fence
signals (a calloop source), or at the next capture if that comes first, so a
client's next frame cannot reach the GPU ahead of the composition; sent at
handoff they raised composited HEVC 4K60 p99 frame age from about 5 to 10.6 ms.
A fence that cannot be exported is waited for on the compositor thread as
before. PyroWave packet pacing starts before compositor preparation and
rendering; the render and encoding consume the same frame budget rather
than extending it. Failed rendering, or a fence that never signals, stops
capture rather than publishing or recycling a buffer with uncertain GPU ownership.

A visible cursor or Steam notification does not by itself force composition;
see [late composition](COMPOSITOR.md#late-composition-cursor-and-steam-notifications).
Commits are latched only once their DMA-BUF finished rendering
([buffer readiness](COMPOSITOR.md#buffer-readiness)), so direct export never
hands the encoder a frame still queued behind a game's GPU work.

Direct export may bypass GLES composition for a scaled single-surface focus
window only when the active encoder uses the conventional converter's centered
aspect-fit path (`CaptureBackend::set_scaling_fit(true)` -> `InputConverter`
`fit_viewport` with 2x2-supersampled bilinear sampling and black borders) and
the scene matches that exact contract: `UpscaleScaler::Auto` (downscale) or
`Fit`, `TextureFilter::Linear`, `global_scale == 1.0`, unit output scale, zero
window/surface origin, uncropped buffer-sized surface view, and no visible
cursor or overlays. PyroWave (which stretches to fill the negotiated extent),
non-fit scalers (`Integer`, `Fill`, `Stretch`), nearest-neighbour filters and
any layered or cropped scene stay composited.

## Encoding, caches and queue selection

Conventional conversion uses `pipeline/convert.rs`, the only RGB-to-YCbCr
path of H.264, HEVC and AV1: one compute dispatch writes NV12, P010, 4:4:4 or
4:4:4 10-bit planes, optionally compositing the cursor and a notification. It
writes the encoder's input itself wherever the driver allows that:

| Input | Written by |
| --- | --- |
| Vulkan Video slot, VA-API NV12 and P010 surface | The image shader, through `STORAGE` views of the planes (2x2 pixels per invocation), where the driver supports that for the image or the surface's modifier |
| NVENC buffer | The buffer shader, as whole 32-bit words (4x2 pixels per invocation, no atomics or buffer clear) |
| Any other: packed 4:4:4 VA-API surfaces, drivers without such views | The buffer shader into the converter's own buffer, then one buffer-to-image copy |

The extra copy reads and writes the whole frame before the encode can start.

NVENC HEVC 4:4:4 10-bit uses a pitched CUDA-imported buffer with three
full-resolution Y, Cb and Cr planes. The shader writes the samples in the
high bits of 16-bit words. The planes share the row pitch and padded height.
The existing external buffer handoff makes all three planes visible before
NVENC reads the slot.

4:2:0 chroma is generated where the encoder signals it. H.264 and HEVC use
the 2x2 mean, centered in the block, and signal `chroma_sample_loc_type` 1.
AV1 has no code for centered chroma, so it uses left siting (a [1 2 1]/4 filter
across the even column, averaged over both rows; one extra source column per
4x2 block) and signals `CSP_VERTICAL`. Decoders that ignore the signaling
assume left siting, which AV1 now matches. The creation-time self-check
verifies both positions on every subsampled format.

The converter keeps three extents apart. The *frame* is the negotiated stream
size. The *conversion extent* rounds it up to the codec's block size
(macroblock, CTB or superblock); it always fits Pixelforge's input image, whose
coded extent is aligned to that block and the device granularity, and its extra
pixels replicate the nearest frame edge, so alignment padding is deterministic
and cheap to encode while the codec's cropping metadata hides it. The *buffer
extent* rounds up to whole 4x2 blocks: every plane row starts on a word and is
a whole number of words, and the copy regions address the conversion extent
with `bufferRowLength`, so any extent works without partial-word writes and the
samples past it are never copied. H.264 and HEVC cannot crop 4:2:0 to an odd
extent; stream validation rejects those (4:4:4 and AV1 accept them).

The vendored Pixelforge patches also round the input and DPB image widths up
to 64 texels within the GPU's maximum coded width. This keeps NVIDIA's 8-bit
4:4:4 chroma pitch consistent at widths such as 1360, 1440 and 2400: input
chroma is read, and reconstructed chroma written, inside the image. The
picture's coded extent stays aligned to codec blocks and device granularity;
cropping/render metadata retains the negotiated frame size. Additional image
columns are outside the picture. AV1 frames are coded on the implementation's
picture grid (`codedPictureAlignment`, 8x2 on RADV) with the negotiated size as
render size, so the encoder reads the converter's edge padding instead of
filling the grid remainder itself. See
[local dependency maintenance](../vendor/pixelforge/LOCAL_CHANGES.md).

In CBR mode some encoders pad every frame to the per-frame bit budget with
filler data (H.264 NAL type 12, HEVC `FD_NUT`, AV1 `OBU_PADDING`); RADV does so
for all three codecs. With the one-frame virtual buffer that would send every
frame at the negotiated bitrate. The packet consumer removes these units
(`pipeline/padding.rs`) before HDR metadata injection and packetization, so the
transmitted size follows the encoded content; decoders discard padding, and
the remaining bytes are unchanged.

Pixelforge owns profile construction and capability/extent calculations. Setup
queries the exact encoder configuration, including usage hints, then checks
Pyroshine's AV1 minimum-frame policy before allocation. Conversion bounds use
`Encoder::input_image_extent()` from the created encoder, separately from its
`coded_extent()`; GPU fixtures compare both with the queried capabilities.
Encoder driver errors preserve their `vk::Result` and operation context.
`ERROR_DEVICE_LOST` stops the session; rendered error text does not decide
recovery. The existing source-release and IDR recovery rules still apply.

The shader writes each block sample by sample without private arrays or
loops. Every converter first converts a small edge-padded pattern on its queue
(`convert/self_check.rs`) and compares it with the CPU reference in
`convert/reference.rs` (standard
BT.709/BT.601/BT.2020/PQ equations, round-to-nearest quantization); a mismatch fails
the stream setup with an error naming the plane and block column, rather than
streaming corrupted color. This check covers the buffer shader. The image shader that
writes VA-API surfaces is checked the same way when the stream is set up, into ordinary
images of the same formats; if it or its pipeline fails, frames are copied into the
surfaces instead, with a warning in the log. The image shader of Vulkan Video slots has
no check on the user's GPU, only the hardware tests. Edit `convert.comp` or
`convert_image.glsl` in `pipeline/shaders/` and regenerate the embedded SPIR-V with
`scripts/build-shaders.sh`.

The conversion submits to the dedicated compute family by default
(`conversion_queue`), which measured lower game-FPS impact than the graphics
queue alongside a GPU-bound game; `graphics` remains available for A/B
comparison. Pixelforge shares the input image concurrently with that family.
The conversion writes into the encoder's current input slot
(`Encoder::input_slot`) and signals a Vulkan 1.2 timeline semaphore
(`InputConverter::submit_convert`). On Vulkan Video, the encode submission
chains directly onto that timeline point (`Frame::input(slot).wait(&[point])`)
so VCN starts as soon as compute finishes on the GPU without a CPU fence
round-trip in between; `InputConverter::finish_convert` then waits directly on
that timeline semaphore value (bounded at 5 s), samples GPU conversion timestamps 1-in-16, and releases the source
DMA-BUF and
transient imports immediately. The encode is submitted while they are still
imported, so RADV attaches its fence to the source buffer as a writer, although
the encode never reads that buffer: an implicitly synchronized client that
draws into it again waits for the encode too (3.5 ms for 4K HEVC on an
RX 9070 XT). The compositor gives a client's buffer back at a later refresh
tick, when the encode has usually ended, and clients held the 120 FPS of a 4K120
stream; whether one that could draw faster loses frames was not measured.
Submitting the encode only after the conversion leaves the buffer free at once.
At 4K120 its delay was within the noise in three of four workloads, about 30 µs
longer in the fourth, and it took about 3 % of a core less in three. Compare
both orders again before releasing buffers sooner. A GPU
that stops without reporting device loss stops the stream like device loss
instead of hanging the encode thread, and the converter refuses further work
because its submission is still pending. Everything that submission uses is then
kept until the process ends rather than freed: the source and layer imports, the
converter, the encoder whose input it writes, the self-check's source, and with
them their Vulkan device, since destroying a device waits for its queues. The
next session opens a device of its own. Once something was kept, Pyroshine ends without
the drivers' exit handlers (`kept::exit_process`): NVENC's wait without end for a session
that is still open. VA-API and NVENC continue to wait for
conversion completion before submitting, and submit before the source's import is
freed (0.4 to 0.7 ms on an RTX 3080): their drivers submit through contexts of their
own, which never contain it. Pixelforge's readback thread recycles caller-returned `Vec<u8>` packet buffers through a bounded `PacketBufferPool`
(`Encoder::packet_buffer_pool`) to avoid per-frame `mmap`/page-fault overhead
on large compressed frames.

Conventional encoding uses Pixelforge's asynchronous pipeline with two owned
completion credits spanning submission, readback, packetization, queue residence
and socket submission. The capture thread issues demand only below that bound;
IDR replays use the same gate. The consumer moves each credit into its batch
rather than freeing it at enqueue. RAII also covers queued encoder messages,
packetization errors, sender failure, cancellation and discarded epochs.

VA-API and NVENC keep one input slot (input surface plus coded buffer) per
credit. A slot is held from conversion until its bitstream is read back, inside
one credit, and slots are used in order, so the slot a newly admitted frame
converts into is always free; a further slot was never used.

Two credits let one frame encode while the previous one is read back,
packetized and sent. A third credit cannot add throughput once the encoder or
the link is the bottleneck: its capture waits for one of Pixelforge's two input
slots (inside the encoder's `input_image`), behind the previous encode, or
behind the previous frame's socket send, and ages there. Releasing a credit
wakes the capture thread (`shard_batch::CreditWake`), so demand is raised as
soon as the oldest frame completes rather than at the end of a frame-interval
wait; the capture then lands on the next refresh tick (or, under VRR pacing,
at once). Without that wakeup two credits lose about a quarter of the
saturated frame rate, and with it three credits keep three frames queued in
front of a saturated link. Do not raise the bound to recover throughput without
re-measuring frame age under encoder and link saturation.

`MOONSHINE_CONVENTIONAL_FRAMES_IN_FLIGHT` (1–3) overrides the bound for A/B
measurement on other hardware; it is a diagnostic, not a setting. Benchmark
summaries report frame age, the encoder-slot wait and how many frames were
outstanding at each submission (see [benchmarking](BENCHMARKING.md#output)).

A picture that stopped changing for 100 ms is encoded again at the stream's rate for
half a second, then less and less often until the compositor's repeat once a second is
enough (`pipeline/still.rs`). Each repeat spends another frame's share of the bitrate on
what the moving picture left out. Captures that the compositor sends without a change
(`ExportedFrame::unchanged`) do not start this again, and a game above ten frames a second
never does. PyroWave does not need it: each of its frames is coded whole.

The encoding thread reads the client's key frame requests and loss reports
before it waits for a capture and again when that wait ends. The wait takes most
of each interval, so most requests arrive during it; read only before it, they
would be answered one frame later, also on a static scene.

A requested IDR on a static scene (no new capture within a frame interval) is
replayed from the converter, not from the encoder's input image: Pixelforge
rotates two input slots and advances on every encode, so the current slot
holds an older frame or none. The last completed conversion is still in the slot
the shader wrote, or in the converter's output buffer where the slot received a
copy, and is copied into the current slot before it is encoded. For VA-API and
NVENC the encode of that older slot may still run; both only read it.
The IDR stays pending across loop iterations until a recovery or a new frame is
actually submitted, including while network credits are exhausted.

Network output storage is bounded by the credits: two frames, or at most three
with the diagnostic override. For a negotiated wire shard
size `S`, GameStream's maximum four unprotected blocks of 1023 data shards
bound it by `N * 4092 * S` bytes for `N` credits (sixteen blocks, `N * 16368 * S`,
with the PyroWave extended FEC layout); protected blocks have at most 255 total
shards. PyroWave frames are also bounded by their 3 MiB budget.
This is a representability bound, not a desired queue size. TRACE completion
records expose current/high-water output frames and bytes. An indefinitely
blocked socket can make those frames indefinitely old; stop and pause interrupt
socket waits, and pause is acknowledged only after old delivery is disabled.
No arbitrary already-encoded predictive frame is dropped to meet an age target.
Transport loss requests an IDR; epoch discard is followed by the existing reset
and IDR activation contract.

The source DMA-BUF's GPU-read completion remains independent of these network
credits. Do not use kernel submission as source-read completion or proof of
receiver delivery.
Rejecting capture before encoding preserves predictive reference
chains; discarding encoded reference frames can break decoding until an IDR.

PyroWave encodes and reads back each frame synchronously on its encode thread,
then hands the packetized frame to the sender with a credit and goes on to the
next capture; the same two-credit bound (`FrameCredits`) limits frames admitted
and not yet sent. A full-budget frame is paced over its whole bitrate window,
about one capture interval, so when PyroWave held capture admission until send
completion that completion raced the next refresh tick: the slack was one GSO
chunk interval (about 0.3 ms at 1.3 Gb/s and 4K120, shrinking as bitrate grows),
and any later completion lost the slot. With two credits the next frame is
captured on its tick and encoded while the previous one is still being paced
out, then sent right after it, in order. A sustained slow link holds the
second credit and capture demand is withheld, so captures, not encoded frames,
are skipped and no backlog of rendered scenes builds; at most one encoded frame
waits behind the one being sent. Epoch changes discard queued frames whole
(see transport ownership below); a frame is never dropped part-way.

A frame whose send window elapsed during encode, or while it waited behind the
previous frame, is paced to finish before its next capture slot (at up to four
times the bitrate) rather than over a fresh full window; a frame that lost only
part of its window is never sent faster than that either.
`MOONSHINE_PYROWAVE_FRAMES_IN_FLIGHT` (1–3) overrides the bound for A/B
measurement; `1` restores the serialized pipeline. It is a diagnostic, not a
setting.

Under a GPU-bound game the PyroWave encode itself, not the transport, limits
the rate: its work (about 0.6 ms at 4K) takes 4–6 ms on AMD's compute queue
beside the game, or queues behind the game on the graphics queue for 7–15 ms,
and the synchronous encode cannot take the next capture before it finishes.
Overlapping the transport does not change that.
PyroWave is paced with `clock_nanosleep` on the dedicated `video-tx` OS thread. Conventional inter-frame codecs (H.264, HEVC, AV1) also pace GSO chunks on the same path, using bounded burst pacing anchored to send time at up to four times the negotiated stream bitrate, never below 100 Mb/s (capped at 80% of the host's known physical Ethernet link), or at the [link's own pace](#pace-of-h264-hevc-and-av1-on-a-known-link) between two wired ends. Single-chunk conventional frames still send immediately with zero delay, while large P-frames and unprotected multi-megabyte IDR/scene-change frames stay below the OS default `SO_SNDBUF` (~208 KiB) and do not burst at host NIC line rate into slower downstream hops. GSO and per-datagram fallback share the same readiness retry and observed `WouldBlock` counters. An observed readiness wait or a long stall moves the remaining pacing schedule back at the pace the frame had; no overdue later chunks are released together. A chunk holds at most 16 datagrams and no more bytes than 16 ordinary ones (two of the largest jumbo packets), with GSO and without; that is the largest burst within the schedule.

A client behind a slow port or adapter with a small buffer can lose conventional frames to these
bursts although the port carries the bitrate. `transport/loss_pace.rs` reads the client's FEC reports:
three lost frames within two seconds start a trial at one and a half times the stream's rate, never below
50 Mb/s, in groups of 250 µs. The slower pace is kept only if the client then loses fewer frames, judged
against full speed when some are still lost, because on a lossy link it would only add delay. An answer
holds for 30 seconds, and up to ten minutes when the same one is found again. A client that connects, or
moves to another address, starts at full speed. PyroWave frames get a slower pace of their own from the same
trials ([a slower hop on the way](PYROWAVE.md#a-slower-hop-on-the-way)); browser streams are not affected.

Neither the conventional pipeline nor PyroWave caches DMA-BUF imports across
frames: each imports the frame's source and overlay layers for one submission,
creates their views for that submission, and destroys views and imports once its
fence has signaled (see
[resource bounds](LONG_SESSION_PERFORMANCE.md#resource-lifetimes)). A buffer
that stays imported stays in the Vulkan device's submission BO list (for example
RADV's device-wide `global_bo_list` when `bufferDeviceAddress` is enabled),
making later submissions wait under implicit synchronization for whatever the
game is rendering into the *other* swapchain buffers — and attaching the
encoder's fence back onto those buffers. With a GPU-bound 4K game on an RX 9070
XT, keeping the game's swapchain imported held every HEVC 4K60 frame for the
game's next frame (frame age 14 ms vs 5.8 ms importing per frame), and on a
dual-GPU host (RX 5700 XT rendering + Radeon 760M encoding PyroWave) keeping
all four swapchain buffers imported stalled PyroWave submits for 11–14 ms on
the rendering GPU's `sdma1` PRIME blit for the next frame while PyroWave itself
took under 3 ms. The price of per-frame import is small (~15–100 µs CPU plus
mapping at submission).

`[stream.video] pyrowave_queue = "auto"` encodes on the graphics queue, except on
AMD GPUs with a compute queue family of their own: there a finished frame (direct
export, Desktop Mode, or a composited one the CPU waited for) is encoded on the
async compute queue, and a composited frame whose render is still running behind
that render on the graphics queue. Both use normal (`MEDIUM`) priority. The queue may change between two frames, because each
submission has finished before the next one is made
(`every_queue_encodes_the_same_picture_on_gpu`). `graphics` and `compute` fix the
queue for A/B measurement. Only `compute` requests
`VK_QUEUE_GLOBAL_PRIORITY_HIGH_KHR`, which Granite applies to async compute alone
and AMD's driver grants only with `CAP_SYS_NICE`; without it the encode stays on
compute at normal priority. A queue that cannot be selected falls back to
graphics, and the `PyroWave queue selection` log line records the queue and the
requested and achieved priority.

On the graphics queue an encode waits for the frames a GPU-bound game has queued
there, usually two. Measured on an RX 9070 XT beside `gpuload`
(`scripts/gpu_interference/`), a synthetic load that renders 140 FPS alone and
stands in for the game:

| Streamed application | Graphics queue | Compute queue |
| --- | --- | --- |
| vkcube, 4K120 4:2:0 | 62 FPS, 14.3 ms median age | 120 FPS, 7.5 ms |
| vkcube, 2880x1920 at 120 FPS, 4:4:4 | 62 FPS, 13.4 ms | 120 FPS, 6.7 ms |
| noise shader, 4K120 4:2:0, 1 Gb/s | 63 FPS, 20.2 ms | 80 FPS, 8.2 ms |
| noise shader, 4K120 4:4:4, 1 Gb/s | 61 FPS, 21.4 ms | 79 FPS, 8.8 ms |

The load kept its frame rate (141 against 139 FPS). `auto` applies this to every
AMD GPU with a separate compute family, although only the RX 9070 XT was
measured: not integrated GPUs, older generations or AMD's other drivers.

Without a load the compute queue is the slower one: an encode takes 0.1 ms
(1440p 4:2:0) to 0.6 ms (4K 4:4:4) longer, and at 4K 4:2:0 the frames arrive less
evenly (standard deviation 192 instead of 63 µs). Under bitrate pacing the frame
still leaves within its window. Under link pacing, which a wired Nightjar client
gets, it leaves that much later: 6.3 instead of 5.9 ms after the capture at 4K120
4:2:0 and 6.9 instead of 6.3 ms at 4:4:4 (1 Gb/s, 2.5 GbE).

An older measurement of direct frames had graphics ahead (54 against 36 FPS), when
the encoder still ran 84 to 96 dispatches per frame instead of a few large ones, so
measure both queues again after a change to the encoder's passes, with a GPU-bound
load: vkcube alone shows no contention. NVIDIA measured the same on either queue,
and Intel was not measured.

Composited frames are the opposite case: their render has already waited behind
the load. 4K60 ran at 60 FPS with the encode right behind the render, at 40 FPS
with it on the compute queue, and at 30 FPS when it joined the graphics queue
after the render.

Capture follows client demand. A pause (client detached or reconnecting)
clears the stream's media demand until the next epoch is activated: the encoder
then requests no captures and replays nothing, so capture, conversion, encoding
and packetization stop once in-flight work drains, no import of the client's
buffers remains, and the audio encoder returns PCM to the Pulse server without
encoding it. The compositor keeps
presenting to the application and Pulse keeps serving it. The encoding thread
sleeps meanwhile (and before `StartB`): `MediaDemand` wakes it when demand
changes and when a reconfiguration, reset, start or stop is queued for it, so a
resumed epoch activates at once instead of at the thread's next poll. After
60 seconds without a client the thread drops its encoder (conventional: once
nothing is in flight, through the reconfiguration drain), returning its GPU
memory to the game: 62 MiB for HEVC and 204 MiB for PyroWave 4:4:4 at 4K on an
RX 9070 XT. The next reset or reconfiguration builds a new encoder before its
epoch activates; that resume showed its first frame after 0.8 s (HEVC) and
0.5 s (PyroWave), against about 40 ms with the encoder kept. After demand
returns, a replay of the last frame (static-scene IDR, PyroWave resend) waits
two frame intervals so a fresh capture can arrive first.

With [`[compositor] detached_frame_rate`](CONFIGURATION.md#compositor) set, the
compositor also sends frame callbacks only at that rate while the encoder
reports that no client receives the stream (`CaptureReceiver::set_delivering`,
which unlike capture demand ignores a merely busy encoder). Games paced by frame
callbacks then render less: at 10 FPS on a 120 Hz stream vkcube's GPU time
fell from about 13 to 1.5 ms per second. Buffer releases, input and the refresh
grid continue, so the first tick after a client returns sends callbacks again.

Each encoder epoch packetizes on its own `video-packetize` thread, so FEC and
encryption (about 1 ms for a 1 MB encrypted 4K frame) never occupy a Tokio
worker. Frames are still packetized one at a time in order. The paced sender
has its own `video-tx` thread, which sleeps with `clock_nanosleep` until each
chunk's deadline.

As their first call, most of the stream's threads ask the scheduler for what
they need (`session/scheduling.rs`), without a privilege. With a shorter EEVDF
slice (`sched_setattr`, Linux 6.12 and later; older kernels are left alone) a
woken thread runs before a game's thread has used up its own slice, for the
same share of the CPU. A thread whose slice ends before its work waits for the
game again, so threads with more to do get a longer one. Packetizing can take
longer than its slice too, but there the shorter wait for an encoded frame
gained more:

| Slice | Threads |
| --- | --- |
| 100 µs | the encoders' readback threads, `video-packetize`, `video-tx`, sound capture and encoding, `gamepad-input`, `virtual-pad`, `uinput-proxy` |
| 1 ms | compositor or desktop capture, `video-pipeline`, the Tokio threads: the workers, which receive the input, and the blocking pool |

The `video-fec-*` threads keep the default slice: with 100 µs or 1 ms,
packetizing a 4K60 HEVC frame beside a busy game took twice as long.

The compositor's 1 ms is a compromise for input. Beside threads that never
pause, frames do better with its default slice (p99 from capture to last packet
5.2 instead of 5.5 ms for HEVC 1440p120, 8.7 instead of 9.5 ms for PyroWave
4K120), and without any slice direct captures start more punctually still.
Beside a game that pauses now and then, frames do the same either way, captures
are 0.2 to 0.6 ms more punctual at p99 with 1 ms, and a mouse event waits about
0.2 instead of 0.6 ms at p99.

`video-tx` also sets its timer slack to 1 ns; the default ends each of its
sleeps about 50 µs late.

Limits:

- What these threads start, Xwayland included, gets the default slice again
  (`SCHED_FLAG_RESET_ON_FORK`). The flag also keeps a raised priority from
  passing on: when somebody raises the server's priority while it runs
  (`renice`, `ananicy-cpp`), what these threads start later is still back at
  the normal one.
- For that reason a thread that already has a raised priority does not set the
  flag. Where the service has one from its start (NixOS), Xwayland keeps the
  short slice, and the Tokio threads, which start the application, do not ask
  for one.
- Timer slack has no such flag, so only `video-tx`, which starts nothing,
  changes it.

Beside 16 threads that behave like a CPU-bound game on a 16-thread CPU, this
took the p99 from capture to last packet from 17.4 to 9.3 ms for PyroWave 4K120 at
1 Gb/s and from 12.1 to 10.9 ms for HEVC 4K60. A nice value of -10, which needs a
privilege, did less than the slice.

The packetizer computes Moonlight's Reed–Solomon parity directly from a shared
256-byte table of GF(256) inverses. For parity row `j` and data column `i`,
the coefficient is the inverse of `(parity_count + i) XOR j`. The sender only
needs these rows, so changing block sizes requires no matrix construction.

On x86-64 with AVX-512F, AVX-512BW and GFNI, the packetizer computes up to
four parity rows per pass over the input, 128 bytes per row at a time in
registers, for any parity count and shard size. Other CPUs use fec-rs's
GF(256) slice multiplication row by row. Both paths exclude encryption
prefixes and use the same field coefficients.

The packetizer writes the data shards for the whole frame before computing
parity. When multiple large blocks divide evenly among the workers and the
last block fits the same stride, the pool processes disjoint blocks in one
pass. Otherwise the packetizer processes each block in order and splits
large blocks across workers by parity row. A single row group or a block
with at most 1,000,000 bytes of work (`data_count × parity_count × shard_bytes`,
excluding encryption prefixes) needs no separate pool dispatch.

The stream's rayon pool of `video-fec-*` threads
([`fec_threads`](CONFIGURATION.md#streamvideo)) defaults to a quarter of the
host's hardware threads as `available_parallelism` reports them (CPU affinity
and cgroup quotas included), at least one and at most four. The threads end
with the stream. Rayon's global pool would use one thread per CPU, wake all of
them for each block and live for the whole process: on a 16-thread CPU at
PyroWave 4:4:4 4K120 that was ~19,000 wakeups/s and twice the process's CPU
time for the same 120 µs packetization. Eight threads matched four (121 µs at
more CPU time); two took 157–160 µs and one 254 µs.

## Encoder backends and input ownership

Paths in this section are relative to `moonshine-core/src/session/stream/video/`.

The three conventional encoders sit behind `ConventionalEncoder`
(`pipeline/backend.rs`): the loop asks it for the next input target, converts
into it and submits; everything after the encoded packet is shared. VA-API
writes its own SPS/PPS/VPS, slice headers and AV1 OBUs (`vaapi/h264.rs`,
`hevc.rs`, `av1.rs`) so the VUI, color description and level/tier (frame
size, rate and bitrate) match the stream, and reads coded buffers on a
readback thread (`vaapi/readback.rs`); NVENC maps the CUDA-imported buffer and recovers from loss
with reference invalidation. A stream's encoder is the one its profile was
probed with; it never changes during a stream, and a failure is reported like
any other encoder failure.

Mesa's VA-API driver for AMD GPUs gives the video engine a latency target only with its
option `AMD_DEBUG=lowlatencyenc`: an RX 9070 XT encodes a 4K HEVC frame in 3.5 ms with
it and in 9.4 ms without, to the same bitstream. Vulkan Video sets the target through its tuning
mode, but VA-API has no parameter for it. The server and `moonshine-bench` therefore set
the option when they start (`gpu.rs`, `request_low_latency_encoding`), before any thread
runs and before the driver reads it. Applications, commands of clients, the tray and a
restarted server get the variable as it was (`restore_driver_options`). Mesa knows the
option since 24.2; older versions ignore names they do not know, so VA-API stays at its
old speed there. Ubuntu 24.04 was released with Mesa 24.0 and has 25.2 in its updates.

NVENC runs the P1 preset with ultra-low-latency tuning and keeps the first pass at a
quarter of the resolution which that preset turns on; the debug log names what the
driver chose. Without it an RTX 3080 encodes 4K HEVC in 5.2 instead of 6.7 ms, but at
20 Mb/s single frames then exceed the one-frame budget by up to 30 % instead of 5 %,
and quality drops by up to 0.3 dB.

The native encoders share their input with other drivers, so ownership is
explicit. The NVENC input buffer is released by the converter queue to
`VK_QUEUE_FAMILY_EXTERNAL` (CUDA belongs to the same driver) before the
conversion signals completion. VA surfaces come from another driver and are handed over
through `VK_QUEUE_FAMILY_FOREIGN_EXT`, so VA-API needs
`VK_EXT_queue_family_foreign`. Captured DMA-BUFs (game buffers, overlay
layers) are written by other drivers too and are acquired on first use from
the foreign queue family where the driver has the extension, else from
`VK_QUEUE_FAMILY_EXTERNAL`. An input slot is reused only after the
encoder's work on it completed: a VA submission that failed after the driver
may have accepted it is synced first, and if completion cannot be established
the stream ends and the VA objects are left to the driver rather than
destroyed. The same holds for an NVENC frame whose bitstream could not be
locked or unlocked, or whose input could not be unmapped: the slot stays
taken, every later call fails at once with the cause, and the session, its
buffers and their device are kept until the process ends. A driver-flagged corrupt VA coded buffer fails the frame, which
forces an IDR. An NVENC color change stays pending until NVENC accepts the
reconfiguration, so no frame converted for a new color description is encoded
under the previous one.

PyroWave is a separate codec (`bitStreamFormat` 3); it never impersonates a
conventional codec and has no CPU or alternate-codec fallback. `pyrowave.rs` and
`pyrowave/` own the C API's unsafe boundary: exact ABI checks, handle ownership, and
destroying child resources before the device and library. See
[PyroWave](PYROWAVE.md).

## Live conventional bitrate and reference recovery

Fixed negotiated bitrate remains the default. Conventional encoders accept an
internal generation-scoped request with requested/accepted bits per second,
staged/applied outcome and first affected encoder display order. The bounded
mailbox coalesces commands; the empty encoding path reads one atomic. Status is
applied only after a successful picture submission, and a failed installation
reports failure and restores the previously accepted rate. Reconnect clears stale
commands and restores the negotiated rate before its new IDR. Display order is
queried from each encoder, since a failed Vulkan attempt can consume an order.

Accepted rates stay within the startup budget (and the Vulkan profile's
`maxBitrate`). This keeps bitstream storage, sequence level and receiver capacity
valid while allowing decreases and increases back to the original ceiling.
Vulkan changes rate control at a video coding boundary without RESET; VA-API
sends RC/HRD parameters on the following picture with reset clear; NVENC submits
a candidate bitrate/VBV configuration with resetEncoder and forceIDR clear and
commits it only after SDK acceptance. Changes neither rebuild the encoder nor
request an IDR. Existing color/epoch changes retain their own IDR requirements.
The packet consumer then sends the new rate to the pacer ahead of the first frame
encoded at it (`VideoPacketMessage::PacingBitrate`), since frames leave at a
multiple of the bitrate unless a [known link](#pace-of-h264-hevc-and-av1-on-a-known-link)
sets their pace. The benchmark drives the same path with `--rate-change`.

VA-API H.264/HEVC retain up to four reconstructed short-term references, one
active prediction reference and no reorder delay. Storage has an additional free
reconstruction; codec headers and VA picture lists describe the retained DPB.
H.264 uses explicit PicNum selection for an older parent; HEVC carries the retained
negative-POC set and marks only the selected parent as used. Loss taints every
submitted descendant, including queued pictures; recovery chooses the newest
trusted retained parent strictly before that loss. Further loss can taint a
recovery picture. IDR clears trust; unsupported/unknown active-reference capability
keeps the one-reference fallback. AV1 retains its existing keyframe recovery.

NVENC invalidates through the submitted head and records only a successful native
interval. Covered feedback coalesces native calls but still requests a recovery
picture, including on a static desktop. An explicit preset DPB depth bounds safe
anchors; a driver-managed zero depth keeps SDK anchor selection without treating
the 16-call cost bound as retention. Invalid/future requests, exhausted known
anchors or SDK failure request IDR. Neither the default preset nor its reference
depth changes. Loss at the epoch IDR, and wrapped/ambiguous client feedback,
also fall back to IDR.

The moving-picture loss fixtures drop dependent pictures and the first recovery
picture, then compare surviving decoded output with its own source. Set
`MOONSHINE_TEST_RFI_FRAMES=270` at 1280x720 to exercise picture-number/POC wrap.
Continuous codec fixtures also lower, restore and clamp live rates and check that
rate changes add no keyframes. Real Nightjar/Moonlight packet-loss, long-run VBV
settling and GNOME capture remain separate hardware/client acceptance checks.

## Frame failures

All encoder backends report frame failures through
`pipeline/failure.rs` with the failed stage, a recovery (`DropFrame`,
`RequestIdr` or `Terminal`) and whether the source's GPU reads are not
submitted, completed or unknown. Only the first two release the source for
reuse. Device or API loss is terminal; a recoverable failure that repeats for
300 frames and 5 s without success is escalated. A terminal failure ends the
pipeline, which stops the session.

A conventional encoder can stop working while the GPU goes on, for example after
the kernel reset its video engine: the driver then refuses every frame, each
after a second. When three frames in a row failed in the encoder itself
(submission or readback) over at least 2 s, the epoch ends and a new encoder of
the same backend takes over for the same client. Failed imports and conversions
do not count, and one good frame ends the streak.

- The old encoder must first report every frame it was given as done. Otherwise,
  and after device loss or a stalled conversion, nothing is replaced: the stream
  ends as described above, and what the driver may still use is not freed.
- Frame numbers, RTP clock, live bitrate and HDR state carry on (`Handover`), and
  the first frame is a key frame, so the client sees only a gap in time. VA-API
  opens a new display; the capture GPU's Vulkan device stays.
- What broke the engine may last. The first replacement is immediate, the next
  ones follow pauses of 1, 2 and then 4 s, which a reconnecting client ends. After
  25 s of this the stream ends with its cause. An encoder that lasted 10 s and
  sent 10 frames starts the count over (`Replacements` in `pipeline/failure.rs`).

PyroWave has no such encoder state: it is compute work on the capture GPU, which
works or loses its device.

## Transport ownership and outcomes

Paths in this section are relative to
`moonshine-core/src/session/stream/video/transport/`.

`packetizer.rs` preserves Moonlight's RTP/NV framing and
sequencing. Each frame's shards live in one contiguous `ShardBatch`
(`shard_batch.rs`), which also carries network credits and transport outcomes.
Reed-Solomon FEC (`fec.rs`) covers plaintext shards, then optional AES-GCM
encryption is applied per shard. `fec_mode = "auto"` adjusts parity from the
client's FEC status feedback. `gso_socket.rs` sends with UDP GSO and a
per-datagram fallback; after `WouldBlock` it waits in `poll(POLLOUT)` on the
`video-tx` thread. PyroWave frames are paced across a bitrate-derived window
anchored to capture time; a frame whose window elapsed during encode is sent
before the next capture slot, and the schedule rebases after backpressure rather than bursting. No schedule is
faster than the host's Ethernet link to the client (`link_budget.rs`), which
also bounds the PyroWave bitrate and its automatic FEC. When the client asks for
QoS, `session/stream/qos.rs` marks video and audio with DSCP CS5 and CS7 (IPv4
TOS and IPv6 traffic class) and gives audio the interactive local priority, so
it leads a priority-banded qdisc; video stays best effort there, as the default
priomap would otherwise demote it.

Packetization plans every FEC block first (`packetizer/plan.rs`) and writes into
disjoint views of one pooled frame buffer (`packetizer/writer.rs`); large frames
share the parity and encryption work with the threads in `fec_pool.rs`. Each parity row overwrites its entire slot on the first
input shard and accumulates the remaining contributions by XOR. Prefix bytes
stay outside FEC. Encryption runs in place after parity and metadata. The
sender holds the buffer through completion before it can return to the pool.
The pool keeps up to two buffers of at most 4 MiB each, one sending and one being packetized. A smaller frame
uses only its own byte range for transport and queue accounting. The rest
stays initialized so the next larger frame can overwrite it directly.
Frames above the size limit bypass the pool.

`TransportCompletion` distinguishes successful kernel submission, failure,
epoch discard and cancellation, separately from releasing a useful-work credit.
Logical attempted datagrams/UDP payload bytes count once even if readiness
retries or GSO fallback repeat the socket operation. `would_block_events` and
`fallback_chunks` count those additional operations. Submitted counters increase
only after successful complete socket submission. A cancelled partial frame
retains its successful prefix, with its unsent remainder reported as discarded.
Completion notifications never block resource release. Per-datagram failures
are aggregated into batch counters and warnings are limited to once per second.

Benchmark `FrameStats.enqueue` covers queue handoff/residence and `send` covers
socket work; `total` ends at transport completion for every codec.
`wire_bytes` is successfully submitted UDP payload (including FEC and encryption),
not IP/link traffic or client delivery. The sender summary additionally estimates
Ethernet load with IPv6/UDP and framing overhead. Pipeline enqueue summaries
measure earlier handoff separately and do not report transmission throughput.

### Pace of H.264, HEVC and AV1 on a known link

The multiple of the bitrate protects a slower hop that nobody knows about, and costs 2 to 5 ms for each
frame. It is not needed when both ends say how fast they are. ANNOUNCE then sets `pacing_link_mbps`, and
frames leave at 80% of the slower link, whatever the bitrate is. That needs all of these:

- the route to the client leaves through a physical, full-duplex Ethernet port of known speed;
- that route has no gateway, and the client has an address of the local network: behind a router that joins
  two sites with a VPN, a client across the internet has one too;
- the client reports its wired speed (`x-ss-video[0].pyrowaveLinkMbps`, which
  Nightjar sends for every codec) and no wireless route (`x-rl-video[0].clientWireless`);
- it reports a receive buffer of at least 1 MiB (`x-rl-video[0].recvBufKiB`): a large frame can overflow a
  smaller one while the client's thread is not running. Linux grants 416 KiB with a `net.core.rmem_max` of 212992;
- `pyrowave_pacing` is not `bitrate`. `link`, which accepts one known end for PyroWave, does not do so here.

There can still be a slower hop between the two. Three lost frames within ten minutes end the link's
pace (`transport/loss_pace.rs`). A frame that parity repaired counts too when one of its FEC blocks
missed three packets or more, as behind a buffer that is just too small, and so does a second in which 1%
of the datagrams did not arrive, by the client's arrival reports (`0x5547`). Frames then go at the multiple
of the bitrate again, exactly as on an unknown link, including the trials for
[a slow hop with a small buffer](#encoding-caches-and-queue-selection). The link's pace is tried again
when the multiple has done without a trial for 30 seconds, then for twice as long each time, up to ten
minutes. A client that moves to another address has no known link anymore.

Limits: the client's FEC reports leave out parity that a block completed without, and arrival reports are
followed only while the bitrate adapts (`adaptive_bitrate`). Without them, a hop that drops nothing but parity
is not noticed; no picture is lost, but less repair is left for other loss. A wireless bridge or a powerline
adapter in front of a wired client is not visible either, so only the fallback protects it, and a client
that connects or resumes starts at the link's pace again.

## Measurement and changes needing more proof

Composited captures hand their render fence to the encoder (see
[direct export and composition](#direct-export-and-composition));
`render_fence_handoffs` in the capture summary counts them and
`render_fence_wait_*` measures only the fallback wait on the compositor thread.
Beside a GPU-bound load composited frames still age about 15 ms at 4K60 (HEVC,
and PyroWave in 4:2:0 and 4:4:4): the render itself waits behind the load on the
graphics queue.

[Benchmarking](BENCHMARKING.md) defines latency/GPU/throughput denominators;
[runtime diagnostics](LONG_SESSION_PERFORMANCE.md) explains stall signatures.
Server pipeline latency excludes game rendering, compositor CPU fence waits,
client decode and display. GPU utilization alone does not measure codec cost.

Deferred work needs specific evidence before implementation:

| Candidate | Required evidence/contract |
| --- | --- |
| Explicit EGL-to-Vulkan fence transport for H.264, HEVC and AV1 (PyroWave has it) | Driver support, fd ownership on import failure, semaphore/buffer lifetime, reconfiguration and every encoder backend |
| Direct scaling | Matching crop, origin, borders, sampling and color output |
| RGB conversion/DWT fusion | Equivalent rounding/dithering/HDR output and lower GPU cost across representative devices; a previously measured candidate failed quality/performance checks |
| Overlapping PyroWave encodes | The C API already has two sets of output buffers and fences (`pyrowave_encoder_set_frame_context`), but Granite recycles its own ring of only two frame contexts, and every destroyed import advances it: with a second encode in flight that step would wait for it. Needs a longer ring, or a destroy that does not advance it (a codec patch), submission and readback as separate steps, replay state per context, and a measured gain under GPU contention, where the synchronous encode limits the rate |

Converter changes need the GPU fixtures on every available vendor (select a
device with `VK_DRIVER_FILES`), plus a decoded stream from a real client:

```sh
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core converter_matches_reference -- --ignored --nocapture
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core encode_decode_matches_reference -- --ignored --nocapture
MOONSHINE_TEST_GPU=1 cargo test -p moonshine-core static_recovery_decodes -- --ignored --nocapture
# A GPU that stops during a conversion; the layer reports anything freed too early.
VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation MOONSHINE_TEST_GPU=1 \
  cargo test -p moonshine-core stalled_ -- --ignored --nocapture --test-threads=1
MOONSHINE_TEST_GPU=1 cargo test --release -p moonshine-core converter_timing -- --ignored --nocapture
```

The first compares the dimension matrix (1x1 to 8K, odd and unaligned
extents), every source format, color conversion and range, edge padding, late
layers at the frame edges and the copy into planar images with the CPU
reference; the second encodes, removes rate-control padding as production
does, decodes with `ffmpeg` and checks decoded size, mean error, chroma bias
and the largest per-sample error per codec, chroma format and bit depth. The
per-sample bound catches localized corruption and unencoded padding rows,
which averages hide; the mean error applies to planes of at least one 8x8
transform block (a 2x2 4:2:0 frame has a single chroma sample). On a host that
only runs the packaged daemon, the self-check covers the buffer shader's store
and layout path at startup (the **Color conversion** health check, which also
withdraws the affected profiles) and at stream start: a failure is logged as
`converter self-check failed on this GPU` with the differing plane and block
column.

The encode/decode matrix includes the NVIDIA 8-bit 4:4:4 width regressions at
1360, 1440 and 2400. Run it on NVIDIA hardware when updating the Pixelforge
patches, as one process with the default extents: H.264 4:4:4 at 1440 after
1360 is the sequence whose DPB overrun lost the device. The streaming variant
uses full-range color, low-latency CBR and twelve frames instead of the CQP
quality fixture, so reference corruption that grows over P frames is visible:

```sh
MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_E2E_SAVE_DIR=/tmp/streams \
  cargo test --release -p moonshine-core stream_encode_decode_matches_reference -- --ignored --nocapture
```

`MOONSHINE_TEST_E2E_FRAMES=2880x1920` selects extents and
`MOONSHINE_TEST_E2E_FILTER='H265 Yuv444 Eight'` selects a profile. Saved elementary
streams can be copied to the intended client to test its hardware decoder.
For Intel VAAPI 8-bit 4:4:4, require hardware frames throughout:

```sh
ffmpeg -hwaccel vaapi -hwaccel_device /dev/dri/renderD128 \
  -hwaccel_output_format vaapi -i /tmp/streams/H265-Yuv444-Eight-2880x1920.hevc \
  -vf hwdownload,format=vuyx -f null -
```

Use `format=xv30` for 10-bit 4:4:4 and `format=nv12` for 8-bit 4:2:0.
An FFmpeg exit code alone does not establish hardware decoding: without this
filter it can silently fall back to software after rejecting a profile. HEVC
4:4:4 needs the VPS/SPS Range Extensions constraints that Vulkan StdVideo cannot
express; the vendored patch fills them once before caching the header. Test both
bit depths, plus 4:2:0 and the client reconnect matrix.

To check the actual EGL/GBM capture requests against both encoders:

```sh
MOONSHINE_TEST_GPU=1 MOONSHINE_TEST_PYROWAVE=1 \
  MOONSHINE_PYROWAVE_LIBRARY=/path/to/libpyrowave-shared.so.1 \
  cargo test -p moonshine-core pyrowave_imports_compositor -- --ignored --nocapture
scripts/vendor-pixelforge.sh --check
scripts/vendor-pixelforge.sh --test
```

Use [GPU validation](PYROWAVE.md#validation-matrix), compositor/Steam acceptance
and [reconnect checks](reconnect-validation.md) after pipeline changes. Loopback
runs cannot establish physical network capacity or end-to-end client behavior.
