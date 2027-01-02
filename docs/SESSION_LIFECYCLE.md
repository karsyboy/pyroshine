# Session lifecycle

This guide holds the session manager's contracts: how a launch becomes a
stream, how negotiation and reconnects change it, who may control it, and how
it is torn down. The [architecture overview](ARCHITECTURE.md#client-lifecycle)
shows where these fit. Paths are relative to `moonshine-core/src/`.

## Transitions and negotiation

`session/manager.rs` owns the single optional session; `session/system.rs` builds
its `Initialized`, `Launched` and `Active` states. Application and compositor
lifetime is separate from a client's *stream epoch*: a reconnect can keep the
application while resetting or replacing encoders and transport state.

The manager's parts are in `session/manager/`:

| File | Contents |
| --- | --- |
| `state.rs`, `transition.rs` | Lifecycle state; the tickets that decide who may change it and whether a result may still be committed |
| `launch.rs`, `reconnect.rs`, `teardown.rs` | The transitions |
| `backend.rs` | `SessionBackend`, the seam to everything that creates resources; `session/system.rs` is the production one |
| `session_core.rs` | The lock, status publication and queries |
| `bitrate.rs`, `browser.rs`, `desktop.rs`, `away.rs`, `client_view.rs` | Live bitrate requests, the web interface's Play page, Desktop Mode's deadlines, ending a Game Mode session whose client stays away, what one paired client may see of the session |

A refused request names its reason (`SessionError`) to the caller and changes
nothing.

| Step | Owner and contract |
| --- | --- |
| HTTP launch | Authenticated GameStream API initializes and launches the application and compositor |
| Choice of a profile | Only if a launch has [several profiles](PROFILES.md#the-selection-in-the-stream): it launches the compositor alone, and the application starts later in the running session, whatever its streams do meanwhile (`manager/choosing.rs`) |
| RTSP ANNOUNCE | Validates negotiated formats and numeric domains; for an active session, pauses the live epoch, then publishes pending video/audio contexts |
| RTSP PLAY | After checking every prerequisite, constructs initial streams or commits a reconnect transition. The first PLAY applies the ANNOUNCE output mode (resolution, refresh rate, HDR) to the running compositor before starting streams, or fails; the session context then reports the negotiated mode, as after a reconnect |
| Control `StartB` | Opens the persistent audio/video start latches; tools open the same latches through the manager |
| HTTP resume | Validates and publishes session keys and retains requested session parameters; RTSP remains authoritative for encoded stream properties. Accepted for a streaming session and for a launched (or launching) one whose client gave up before its first PLAY, where the resuming client's PLAY constructs the initial streams; refused before launch and during the first PLAY |
| Unchanged reconnect | Pauses both streams, keeps the video pipeline and Pulse sockets, resets client-visible sequencing and encoder state (IDR), and activates transport before PLAY completes |
| Changed reconnect | Pauses both epochs, reconfigures compositor output only for resolution, refresh rate or HDR changes (configuring existing windows held at the output size to the new size), and commits new video/audio resources before activating delivery |
| Failed ANNOUNCE pause | One medium may already be paused and a worker no longer answers; the session is handed to teardown |
| Cancel, application exit or failure | One teardown stops the application's sandbox and joins every worker; only then can a new launch start |

For Desktop Mode, launch prepares the virtual output, capture GPU probe and
input authorization but does not commit the sole-output display/audio
configuration. The first PLAY applies the accepted format and commits the
prepared output, even when its dimensions match launch; a changed mode first
replaces it. A resume before PLAY can update the client preference without
committing the output. Cancellation restores through the existing guard.

Negotiation invariants:

- **Pending is not active.** Keep pending and active contexts separate until
  PLAY. Epoch barriers ensure old frames and packets never enter a new stream.
- **Validate before changing anything.** Launch, resume and ANNOUNCE values are
  checked against shared numeric domains (`session/negotiation.rs`,
  `VideoStreamContext::validate`) before the manager pauses, rekeys or
  reconfigures. A rejected request leaves the working stream unchanged. The
  domains are consumer limits (representable extents, one-datagram shards,
  32-bit rate control, implemented audio durations), not quality caps.
- **No silent fallback.** An unsupported codec, chroma, bit depth or range fails
  negotiation; the server never substitutes another format.
- **Epochs belong to one generation.** PLAY snapshots its authorization
  generation and the keys published for it under the manager lock; the start
  request or reconnect plan carries that snapshot to every worker, and each new
  epoch (`BeginEpoch`) is activated for that generation. The video and audio
  senders deliver only after `StartB`, to an endpoint discovered by the active
  epoch's generation, while that generation is the current authorization. A
  `/resume` therefore ends delivery to the replaced client immediately, without
  waiting for ANNOUNCE, and interrupts a paced send in progress; a PING of the
  new generation discovers an endpoint but delivers nothing until its PLAY
  activates an epoch. A PLAY whose generation a newer `/resume` replaced while
  it reconfigured fails; the manager records the contexts the workers now run so
  the next reconnect is planned against reality.
- **Lifecycle commands do not wait for `StartB`.** The start latch gates
  capture, encoding and sending only. Pause, reset, reconfiguration and epoch
  activation are served before it, so a client that completed PLAY and
  disappeared before `StartB` can be resumed (unchanged or changed mode).
- **Audio follows the same barrier.** Every reconnect, including unchanged
  settings, runs Pause → producer reset → begin epoch for audio as for video.
  The audio encoder, partial payload and RTP/FEC state are recreated. Pulse
  discards queued PCM before activation. Pulse client connections stay open
  during layout changes while the server rebuilds the output converters.

## Authorization and keys

- Each authenticated `/launch` or `/resume` starts an **authorization
  generation** (`session/authorization.rs`): the paired client's normalized
  address plus fresh session identifiers. RTSP accepts only that address, and
  ANNOUNCE/PLAY commit only within the generation that issued them. RTSP
  possession alone never implies pairing authorization.
- Media PINGs must come from that address and, for clients announcing
  `ML_FF_SESSION_ID_V1`, echo the generation's ping payload; source ports may
  differ for NAT. A PING discovers an endpoint but cannot activate a paused epoch.
- Within a generation the address changes only through `ClientMover`, after the
  client proved the new one to the control stream (`stream/control/roaming.rs`).
  Everything that admits or sends by address reads it from the authorization, so
  nothing goes to the old address from then on, and video, audio and microphone
  resume with the client's next datagrams. The generation, keys, input and epochs
  stay. The move and its conditions are one atomic step: the generation is current
  and not dismissed, the client uses session identifiers, and `EncryptionPolicy`
  asks for no more at the new address than the ANNOUNCE satisfied. Otherwise the
  client must resume and negotiate again. A grant from before the move cannot
  announce or play, and a client that moved negotiates over encrypted RTSP only,
  because it may share the new address with others. Sequence numbers belong to the
  key (`KeyNonces`), as for every other AES-GCM use of it.
- The control stream (`stream/control/peers.rs`) admits candidates by address
  and connect data, but dispatches only the peer that authenticates with the
  HTTPS-delivered AES-GCM key. Only that active peer extends the stream timeout
  and receives feedback.
- The session record names its owner: the certificate that launched or last
  resumed it, or none for a browser and local tools. Requests that end, replace
  or resume a session carry a `SessionScope`, which the manager compares with the
  owner under its lock, together with the change.
- The authorization carries what the client may send. A paired client starts
  with nothing; the web server applies its stored permissions before it answers
  the launch or resume. A later change stays within the generation, so workers
  must compare generations, not treat every authorization change as a new client.
- Session keys (`session/keys.rs`) carry a server-owned generation; consumers
  detect changes by generation, never by the client's `rikeyid`. AES-GCM nonce
  counters for video and control belong to the key bytes through a
  process-lifetime ledger, so recreation, reconnect or a later session reusing
  the key continues the same counters. An encrypted video epoch encrypts every
  shard or emits none; nonce exhaustion retires the key. Audio uses the
  protocol's AES-CBC IV (`rikeyid` plus RTP sequence).

For native Game Mode clients the manager also owns a redacted diagnostic
summary for the current authorization generation. HTTP seeds the summary at
rotation. DESCRIBE and ANNOUNCE update it only while their grant is current. The
current authorization also keeps the last accepted dynamic HDR ANNOUNCE
response and its body digest. Publishing it shares the commit point of the
stream contexts. A byte-identical retry from the same authorized address
returns the response without pausing or publishing another epoch.
Teardown drops it. The diagnostic fields have no role in authorization or stream
selection. See [Game Mode client diagnostics](CLIENT_INTEGRATION.md#game-mode-client-diagnostics).

## Input ownership across reconnects

The authenticated controlling peer owns input. When it disconnects or its
generation is replaced, the control stream releases held keys and buttons,
cancels touch, pen and text input, neutralizes every virtual controller,
cancels pending Home/Guide timers and revokes the feedback route before the
cleanup is acknowledged.

Virtual controllers stay plugged in across ownership changes, so a retained game
does not observe an unplug. The virtual pads' threads hold an owner-switchable
route (`control/input/ownership.rs`), never a peer's channel; feedback produced
while unowned is dropped. The next peer's first input for a slot claims it and
replays LED and trigger-effect state (never rumble). A different controller
identity, a controller missing from the client's active mask, or teardown
destroys the device. A delayed disconnect from a replaced generation cannot
release the new owner's input.

Feedback delivery never blocks: the control loop drains the owner's bounded
feedback channel while it may itself wait to queue gamepad commands, so a
blocking producer could stall input, reconnect and shutdown. When the channel is
full, the route coalesces per kind (the latest rumble supersedes an undelivered
one, so a stop is never lost; LED, trigger and motion-enable state is re-sent
from current state) and the gamepad timer task retries until the owner accepts
it or is revoked. Each pad's thread (input reports and uhid requests) is owned
and joined by the pad's destructor, which therefore returns only after no
feedback callback can run and the kernel device is gone.

## Browser clients

The web interface's Play page is a client of the same session model
(`session/browser.rs`, `management/web/stream.rs`). A browser owns an
authorization generation whose endpoint is a `BrowserEndpoint` instead of a
network address: `StreamAuthorization::admits_peer` is false for it, so no
PING, ENet connection or microphone datagram from the network is ever admitted
for that generation. `SessionManager::stream_to_browser` takes a Moonlight
client's steps: `/launch` (initialize with the endpoint, launch) or `/resume`
for a session whose client left, then ANNOUNCE and PLAY with contexts selected
from the browser's ordered decoder offers (unencrypted, as the WebTransport
connection is). Desktop Mode selects against its live GPU's capability mask
and uses SDR offers; Game Mode uses the startup probe. Resume validates the
current session's offer before rotating its authorization; the selected format
is checked again against the resulting grant. SERVER_READY describes the
committed format. A failed new browser launch restores only the generation it
owns; a stale browser cannot stop its replacement. A session that another
client streams is refused. While the generation is current:

| Path | Browser delivery |
| --- | --- |
| Video | The packet consumer (the conventional one, or PyroWave's) reads the current authorization per frame; for a browser it hands the encoded frame, with its in-flight credit, to the packet handler instead of packetizing. A PyroWave frame goes whole (its wire-v1 bytes, copied because the consumer keeps the encoded buffer for a replay), and its completion is reported at once so a staged live rate applies. Either frame's statistics (`FrameReport`) travel with it and are published once, when the frame is sent or dropped: packets and bytes count when QUIC takes them, which is not delivery to the browser. The handler forwards it under the same start, pause and generation rules as a batch, so capture admission still bounds the frames in flight. |
| Audio | The handler forwards the Opus payload of each data packet; audio FEC is not sent. |
| Control | The control loop adopts the browser's command receiver as the active owner (presence is attached at once), dispatches input, key-frame and invalidation requests and `Start` as the active peer's messages, sends it feedback, and detaches it like a disconnected peer when its link closes. A new generation (a Moonlight `/resume`) sends the browser `Ended`. Browser commands wake the loop as ENet datagrams do. After a full batch of 64 it reads ENet's socket once before the next. |
| Microphone | The receiver takes the browser's plain Opus packets on the same decode path. |

`management/web/stream.rs` carries the endpoint over WebTransport (QUIC, UDP
on the web interface's address and port): upstream Moonshine's wire protocol,
Reed-Solomon shards sized to the path's datagram limit, and a sender that keeps
one frame, with its credit, while more than two frames are queued. It drops the
frame after 500 ms and then goes on with a key frame. Audio, microphone and
control messages do not wait for that frame. A stream
needs a single-use token from an authenticated administrator request, bound to
the page's address and valid 30 s, and the WebTransport request must come from
the interface's own origin and host name. Its self-signed certificate is
replaced every 10 days and pinned by the page (`serverCertificateHashes`).

## Session ownership and shutdown

Losing the client does not end a Game Mode session by itself. The operator can limit
how long it waits (`[stream].close_after_disconnect_secs`, `manager/away.rs`): the
wait starts when a client that streamed leaves, starts again with each `/resume`,
and ends when a client owns the control stream. A session nobody streamed yet is
not limited. Expiry is an ordinary teardown with the reason `client_stayed_away`.
This wait and Desktop Mode's grace count from `ClientPresence::left_at`: their tasks
see only the newest presence, which may skip a client that came and went at once.

The manager's lifecycle is explicit; absence of state never means idle:

| State | Meaning |
| --- | --- |
| `Idle` | No session and no owned resources. The only state that accepts `/launch`. |
| `Live` | A session record (epoch, stop manager, authoritative context, live stream contexts, the application sandbox's name, start latches) plus either the owned state or one in-flight transition that checked it out. HTTP and RTSP see the context in both cases. |
| `Stopping` | One teardown task owns everything. The session is not reported; its keys, pending contexts and authorization are retired, and a replacement launch waits (bounded) for completion. |

**Transitions** (initialize, launch, PLAY start/resume, active ANNOUNCE pause)
validate every prerequisite under the manager mutex, then run in a
manager-owned task with the mutex released. An HTTP timeout or dropped RTSP
connection does not drop the work. Each transition holds its session's
completion token and runs under the session's cancellation, so a stop cancels
it at any await and teardown waits until it hands back what it checked out. A
result commits only if the session epoch and transition id are still current
and the session is not stopping. A failed transition never leaves half-applied
state: it starts a full teardown. Duplicate, premature or stale requests are
rejected without touching the retained application or streams.

The experimental [macOS live controls](CLIENT_INTEGRATION.md#experimental-macos-live-controls)
hold the replacement conventional encoder until the Game Mode compositor has
applied or refused the output and the control worker has queued the resolution confirmation.
Pointer coordinates use the compositor's updated output. A detach during the
transition closes that peer's notification channel and leaves video delivery
paused until reconnect. Encoder setup refusal preserves the old mode.

The application's launch environment is created once, from the context that the session has when the application starts,
including the catalog identity and authenticated client metadata. A browser's
original HDR preference is kept separately from its selected initial format.
The manager continues to publish negotiated mode changes after PLAY, but these
and subsequent resume requests do not rewrite the running application's
launch environment or rerun its pre commands. See
[Configuration](CONFIGURATION.md) for the environment contract.

**Workers** (compositor, video pipeline thread and packet task, audio encoder
and packet task, PulseAudio server, control stream, gamepad thread) register a
`lifecycle::WorkerGuard` before they are spawned and drop it last, after their
sockets, threads, GPU objects and frames. Stream workers produce and send media
only after `StartB`, through a persistent `lifecycle::StartLatch`: it may open
before, during or after workers wait, duplicate opens are no-ops, and a stop
before `StartB` cancels the wait and releases the worker's socket. While waiting
they keep serving pause, reset and reconfiguration commands.

**XWayland** is owned by the compositor (`compositor/xwayland_process.rs`),
which holds a pidfd for the child it spawned. Teardown closes its Wayland
client, waits (then `SIGKILL`s via the pidfd), and releases the display lock and
sockets before the compositor's worker guard drops. A surviving process keeps
the session `Stopping`. A retained-session reconnect does not touch XWayland.

The **compositor thread** is joined before its worker guard drops, and it holds
the capture Vulkan device until then. The GPU driver releases the thread's EGL
state in thread-local destructors after the compositor returns; on NVIDIA,
destroying a Vulkan device while they run deadlocks inside the driver. Since
the video pipeline usually drops the last reference to the capture device, the
device must outlive the thread, not only the compositor loop.

**Teardown** has a single owner per session, started by user cancel, a worker or
application exit (through a per-session watchdog that only hands over), a failed
transition, or service shutdown. In order, it stops the application's sandbox
while the compositor and audio still serve it. An in-flight Game Mode launch
has its own cancellation boundary: it stops the application owner while retaining
capture/audio handles, then hands back to teardown. The start of an application after the
[choice of its profile](PROFILES.md#the-selection-in-the-stream) is no transition, because streams start and resume
beside it. It has the same boundary: teardown cancels it and waits for it first. Other in-flight transitions
retain their worker cancellation boundary. Teardown triggers the session stop,
drops the owned state, waits for every worker and transition,
drops state handed back by transitions, then reports `Idle` and returns freed
heap memory to the system (`malloc_trim` on a blocking thread: each session's
threads get their own glibc arenas, which otherwise keep it). The
sandbox name is recorded before a launch starts, and the lifecycle registers
before any host preparation runs. Cancelling the launch waiter requests stop
of that owner, which retains partial setup resources until teardown.
`Application` drop never blocks; termination and resource release are awaited.

`Idle` requires established application termination **and** completed host
cleanup: every Undo/post command ran, or was skipped at the deadline, and none
is still running. One application lifecycle task is registered by name before running
pre commands. It owns the environment, partial sandbox setup, bwrap and its
pidfd, device resources, the completed Do prefix and post commands. Cancelling
the launch waiter requests stop; concurrent stop requests await the same completion result. The registry
entry is retained during preparation and cleanup, and remains when a command or
helper cannot be confirmed stopped, so a replacement cannot overlap it. A natural exit records its
cause immediately but the exit monitor waits for host cleanup before signalling
worker shutdown. Disconnect and resume do not
run commands again.

The sandbox's init (PID 1 of its namespace) must have exited, which ends every
process left in the namespace. The stop sends the init SIGTERM; it forwards
SIGTERM to every process and SIGKILLs what is left after the stop timeout
(`[sandbox] stop_timeout_secs`, 5 s by default, at most 30 s so the whole stop
stays within its 240 s ceiling); Pyroshine waits 3 s longer on the init's pidfd,
then SIGKILLs it and waits 2 s more (`sandbox::launcher`).
It then reaps bwrap and releases the device helper, uinput proxy and cgroup on a
blocking worker. The helper is stopped before joining the device thread; each
host worker and helper has a 2 s termination bound. An empty cgroup that cannot
be removed is a warning; a populated or unverifiable cgroup is a teardown failure.
Undo commands for the completed Do prefix run in reverse order, then the
post commands in their configured order, only after termination and resource
release are established. The owner records each successfully completed Do
(including empty Do). A failed or cancelled Do is not recorded; it must undo
its own partial changes. A failed pre, Do or sandbox setup enters the same
cleanup path unless termination or resource release cannot be established.
Failed Undo/post commands (a non-zero exit, or a timeout whose group was
confirmed gone) are logged as warnings and the next command runs; they do not
fail the teardown. Commands not started before the shared deadline are skipped
with an error. Only unconfirmed termination stops cleanup and fails the teardown. On ordinary stop,
natural exit, and manager-cancelled Game Mode launch, the session's worker
shutdown is deferred until cleanup. A worker that already failed (or a failed
capture) cannot be kept available; other transition cancellation paths may
also shut workers down first. A failed, cancelled or timed-out host command
has its process group terminated before its leader is reaped. Commands may
start a background service and exit successfully; a process
that escapes the command's group is outside this guarantee.

**Deadlines.** Each host command retains its 90 s execution limit, with up to
2 s for reaping and verifying its process group. The HTTP/browser launch wait
is independently limited to 60 s in total (including capture, preparation and
startup); a timeout requests teardown and waits for cleanup. The total host
cleanup budget for Undo and post together is 180 s including that reaping. Application lifecycle stop has a 240 s ceiling
(`APPLICATION_STOP_DEADLINE`) including cancellation during partial sandbox
setup; the complete Game Mode teardown is bounded by 250 s
(`SESSION_TEARDOWN_DEADLINE`). Desktop Mode keeps its separate 30 s bound. The
packaged and Nix systemd services use `KillMode=mixed` and `TimeoutStopSec=270`
so the initial SIGTERM reaches the server rather than killing its cleanup
children. Existing custom units must allow the same stop budget.

A deadline breach, an unconfirmed application exit, or a host command or
helper whose termination is unconfirmed is terminal: new sessions are refused
and the service shuts down for its supervisor to restart it. The last two are
reported separately. The process then ends without the drivers' exit handlers
(`kept::exit_process`): Mesa's waits for its threads, and one of them may be what
hangs. A hook that merely fails is not terminal. Service shutdown (SIGTERM/SIGINT) waits for the same teardown; it exits
with status 0 only when the session manager is idle. A requested in-place
restart does not exec a new process after incomplete teardown. The failed owner
is retained only in the current process: the existing systemd restart policy may
start a fresh process, and Pyroshine does not keep a persistent rollback journal.
Neither SIGKILL nor a host crash can guarantee completion; scripts should support
recovery from an interrupted operation. A host worker that cannot be joined is
reported as a failure, not as successful resource release.

## Validation

- `session/manager/lifecycle_tests.rs` drives the manager through a fake
  backend with barriers and fault injection at every transition await.
- Stream workers have socket-release tests in their modules.
- Changes to negotiation, reconnects, keys or teardown also need the
  [reconnect validation](reconnect-validation.md) matrix with a real client,
  and the benchmark's [lifecycle cycles](BENCHMARKING.md#lifecycle-cycles) on
  the GPU. Unit tests do not prove remote-client resume.
