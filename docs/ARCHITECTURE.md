# Architecture overview

Pyroshine runs one application at a time in an isolated, headless Linux session
and streams its video, audio and input to a Moonlight-compatible client. This
overview is the map: the components, how data flows between them, the
lifecycle from startup to shutdown, and the invariants every change keeps.
Each section links to the guide that holds the detailed contracts and their
validation steps.

To contribute, start with [CONTRIBUTING.md](../CONTRIBUTING.md); builds are in
[BUILDING.md](BUILDING.md), CI in [TESTING.md](TESTING.md) and releases in
[RELEASING.md](RELEASING.md).
User-facing configuration lives in [CONFIGURATION.md](CONFIGURATION.md).

## Workspace

| Crate | Output | Role |
| --- | --- | --- |
| Root `moonshine` (`src/`) | `moonshine` binary, installed as `pyroshine` | CLI, configuration loading, host checks, service wiring, process shutdown; the desktop tray (`src/tray/`, run as a child process) |
| `moonshine-core` | Library | Every server subsystem: protocol endpoints, pairing, sessions, compositor, encoders, transport, input |
| `moonshine-tools` | `moonshine-bench`, `moonshine-library`, `moonshine-desktop-probe`, `moonshine-pad-test`, `moonshine-sandbox-test` | Developer tools that drive the production code without a client |
| `moonshine-management` | Library | Management contract: JSON documents, D-Bus names, error names and client proxies |
| `web/` (npm, not Cargo) | Static files in `share/pyroshine/web` | The web management interface's React/Material UI frontend |

Native dependencies cross explicit boundaries: Smithay (compositor), Pixelforge
(Vulkan Video encoding, vendored at its upstream release plus the patches in
`vendor/pixelforge-patches/`), the optional PyroWave shared library, libva and
the NVIDIA driver's CUDA and NVENC libraries (all loaded at runtime only when
used), the kernel's uhid interface (virtual controllers), and systemd/logind
over D-Bus. Internal crate names, paths, environment variables
and protocol identifiers keep the upstream `moonshine` spelling.

Core paths below are relative to `moonshine-core/src/`.

## Components and data flow

```mermaid
flowchart LR
  subgraph Client["Moonlight client"]
    C[Client]
  end

  subgraph Server["pyroshine process"]
    HTTP["webserver/<br/>HTTP + HTTPS API, pairing"]
    RTSP["rtsp.rs<br/>stream negotiation"]
    MGR["session/manager.rs<br/>SessionManager"]
    subgraph Session["Session (one at a time)"]
      COMP["session/compositor/<br/>headless Smithay + XWayland"]
      VID["stream/video/<br/>pipeline, packetizer, FEC, UDP"]
      AUD["stream/audio/<br/>Pulse server, Opus, UDP"]
      CTL["stream/control/<br/>ENet control, input, feedback"]
    end
  end

  APP["Application<br/>(bubblewrap sandbox)"]

  C -- "pair / launch / resume / cancel" --> HTTP
  C -- "DESCRIBE / ANNOUNCE / PLAY" --> RTSP
  HTTP --> MGR
  RTSP --> MGR
  MGR --> Session
  APP -- "Wayland / XWayland surfaces" --> COMP
  APP -- "PulseAudio protocol" --> AUD
  COMP -- "DMA-BUF frames" --> VID -- "RTP video" --> C
  AUD -- "RTP audio" --> C
  C -- "input, StartB, IDR, FEC status" --> CTL
  CTL -- "keyboard, pointer, touch, pen" --> COMP
  CTL -- "rumble, LED, HDR, motion" --> C
```

| Component | Responsibility | Does not own |
| --- | --- | --- |
| `src/main.rs` with `cli.rs`, `commands.rs`, `daemon.rs`, `probe.rs`, `services.rs`, `shutdown.rs` | Parse the command line, then run one subcommand or the server: load config, start the application library, run the host probes in a child process, construct services, handle SIGTERM/SIGINT and restarts | Session state |
| `config.rs` | The configuration stages (see [configuration](#configuration-and-persistent-state)) | Runtime reconfiguration |
| `app_scanner/` | The application catalog: discover Steam, Lutris, Heroic, Epic Games Launcher, Bottles, Faugus Launcher and desktop-entry applications, follow their changes, keep stable IDs and visibility choices, render box art | Sessions (a launch copies its entry) |
| `healthcheck.rs`, `healthcheck/`, `gpu.rs` | Check the host (programs, permissions, ports); probe GPU, Vulkan, DMA-BUF and encoder profiles (`healthcheck/encoders.rs`); verify the capture and encode devices are the same GPU | Encoding |
| `discovery.rs` | Advertise `_nvstream._tcp` over mDNS | — |
| `tls.rs`, `clients.rs`, `state.rs`, `durable.rs` | Server identity, paired-client trust, durable `state.toml` | Session authorization |
| `webserver/` | GameStream HTTP/HTTPS API: server info, app list, pairing, launch/resume/cancel, PyroWave bandwidth probe | Stream properties |
| `rtsp.rs`, `rtsp/` | The RTSP server: bounded framing, SDP, the offered capabilities, and OPTIONS/DESCRIBE/SETUP/ANNOUNCE/PLAY. `rtsp/announce.rs` turns a client's request into validated stream contexts or a refusal | Encoders or sockets |
| `ingress.rs` | Bounded, cancellable tasks for accepted HTTP, HTTPS and RTSP connections | Protocol semantics |
| `session/manager.rs`, `session/manager/` | The single session's lifecycle, transitions, authorization generations, keys and teardown | Resource creation details |
| `session/system.rs` (`SystemSession`) | Builds the capture source, application and streams for each transition | Lifecycle decisions |
| `session/application.rs`, `session/application/` | Launch the application in its sandbox: environment, frame limit, pre-launch checks, exit reports | — |
| `session/profile_choice.rs`, `session/profile_choice/` | [The selection of a profile](PROFILES.md#the-selection-in-the-stream) in the stream: a Wayland client in the session's compositor, its picture and what input does | Which profiles a client has; starting the application |
| `sandbox/` | The bubblewrap sandbox (from upstream Moonshine): bwrap arguments and launch, the init (PID 1), the device helper and task that add the session's pads, the uinput proxy and its Game Mode keyboard/mouse relay to the compositor's seat, the per-sandbox user manager, pre/post commands on the host, profiles, [views and layered folders](#what-an-application-sees); a registry by name for the teardown | Session lifecycle |
| `profiles.rs`, `profiles/` | [Profiles](PROFILES.md): their records, home folders and other files, and the shared games in them | Mounting layers (`sandbox/`); launching applications; the running session |
| `session/capture/` | Capture backend selection, start and readiness contract, capabilities, output mode; the shared frame contract (`frame.rs`) and capture admission (`admission.rs`) | Scene, focus, encoding |
| `session/compositor/` | The isolated capture backend: Wayland/XWayland server, scene, focus, cursor, Steam classification, output, capture and frame export | Codec negotiation, transport |
| `session/stream/video/` | Import, convert and encode captured frames; packetize, protect, encrypt, pace and send | Scene composition |
| `session/stream/audio/` | PulseAudio-compatible capture server, Opus encoding, FEC, encryption and UDP; the client microphone (`microphone.rs`: receive, decrypt, Opus decode, bounded playout feed) played as a Pulse source or a Desktop Mode PipeWire source | — |
| `session/stream/control/` | ENet control channel, peer authorization, input decoding and routing, virtual controllers, client feedback | Wayland focus |
| `management/` | Management operations behind the web interface and the local D-Bus transports: status, pairing, clients, configuration store, telemetry, history | Session, pairing or trust decisions (it calls the owners) |
| `gpu_sensors/` | Capture GPU sensors and per-process GPU time for telemetry, support bundles and a client's overlay (`hardware_metrics.rs`) | Anything on a media path (it runs on blocking threads, once per second) |
| `support/` | Redacted support bundles: collection, redaction, archive | Changing server state (it only reads) |
| `session/status.rs` | Public session phase from manager status and control-stream ownership | Lifecycle transitions |

Boundaries to preserve:

- Scene visibility and input focus belong to the compositor. Encoding, packet
  transport and FEC belong to `stream/video/`. Control decoding and virtual
  devices belong to `stream/control/`.
- Surface presentation and native color descriptions belong to the compositor;
  frames carry their declared encoding to the video pipeline.
- Developer tools reuse the production session interfaces through
  `SessionManager`; they do not own a parallel stack.

### Identifiers and errors

`session/ids.rs` gives the session manager's counters distinct types, because
they change at different times: a `SessionEpoch` lasts as long as the
application, an `AuthorizationGeneration` changes with every `/launch` and
`/resume`, and a `TransitionId` names one lifecycle change. Only the manager
creates generations and transition ids. Session key material has a generation
of its own (`session/keys.rs`), which is none of these.

Each subsystem has its own error type and converts it at its boundary; there is
no global one. `StreamError` is what the capture backend and media workers
report, `StreamSetupError` why an audio, video or control stream could not be
set up, `SessionError` why the session manager refused or could not finish a
request, and `SessionFailure` what the operator is told about a launch. Pairing
(`PairingError`), control input (`InputError`) and the sandbox (`LaunchError`)
have their own.

An error carries its reason to the place that handles it, which logs it once
and answers the client or the operator. Recovery and reported causes follow the
error's data, never its wording.

### Layout and upstream

Upstream Moonshine is one crate with its modules in `src/`; here the server is
`moonshine-core`. Upstream changes are therefore ported by hand and files need
not match line by line, with these choices:

- Modules that also exist upstream keep their names and paths below `src/`
  (`session/manager.rs`, `rtsp.rs`, `session/stream/video/pipeline/`), so an
  upstream change leads to the right module.
- Inside a module, files follow responsibility, not upstream's layout. The
  parts of `foo.rs` live in `foo/`, each with one concern and its own tests;
  `foo.rs` keeps the type that ties them together.
- Names are not changed for style (see
  [identity and compatibility](../AGENTS.md#identity-and-compatibility)).

## Process and threading model

The server is a multi-threaded Tokio process. Latency-sensitive or blocking work
runs on dedicated threads that communicate through bounded channels:

| Thread or task | Work |
| --- | --- |
| `compositor` thread | calloop event loop: Wayland dispatch, XWayland, input injection, refresh timer, scene capture |
| `video-pipeline` thread | DMA-BUF import, conversion and encoding (Pixelforge or PyroWave) |
| `video-packetize` thread, one per encoder epoch | Awaits each encoded packet; packetization, FEC and encryption |
| `video-tx` thread | Paces and sends packets over UDP; endpoint discovery and epoch activation |
| `pulse-server` thread | PulseAudio protocol server for the application, including the microphone source's record streams |
| Microphone receive task | Receives, decrypts and decodes the client's microphone datagrams into the playout feed; failures cost only the microphone |
| `audio-encode` thread and audio packet task | Opus encoding, audio FEC/encryption and UDP send |
| Control task | ENet service loop, message decoding, input routing, feedback |
| `gamepad-input` thread | Virtual controller state updates |
| `virtual-pad` thread, one per controller | The pad's uhid device: input reports, kernel requests (feature reports, rumble, LEDs) and feedback |
| Manager-owned tasks | Session transitions and teardown |
| `library` thread | Application discovery, change detection and catalog publication, at nice 10 and idle I/O priority |
| `process-parent` thread | Starts bwrap and the private management bus, and lives as long as the server |

Tokio's own threads end while the server runs: a thread of the blocking pool
after 10 s without work, and a worker turns into such a thread when a task on it
calls `block_in_place`, as a durable write does (`durable.rs`). The kernel sends
a parent-death signal (`PR_SET_PDEATHSIG`, bwrap's `--die-with-parent`) when the
thread that started the program ends, not the process. A program that asks for
that signal is therefore started through `parent_thread::spawn`, never with
`spawn()` on a runtime thread: it would be killed, with a running game, when
that thread ends.

A service manager can give the server a capability as an ambient one (the NixOS
module gives `CAP_SYS_NICE`), which every program that the server starts would
get too. `main` empties the ambient set before the first thread starts
(`service_capabilities.rs`): no child gets a capability, and bubblewrap, which
refuses to start with one, starts. The server's own sets stay, and an in-place
restart raises the ambient set again right before its `exec`.

Every session worker registers a `lifecycle::WorkerGuard` before it is spawned,
so session completion means every worker has exited and released what it owns.

## Startup and capability advertisement

`src/daemon.rs` loads or creates the configuration, starts the application
library (its initial scan runs on the `library` thread while the host checks
run), then runs the health check without waiting for the user's D-Bus session.
Listeners start once the initial catalog is published, or after 30 s with the
manual entries if a scan hangs. `pyroshine healthcheck` runs the same checks
and exits. `--no-health-check` skips the report but still probes GPU
capabilities, and the server refuses to start without DMA-BUF import.

Advertised codecs and HDR come from probes, not from finding a library or
extension name. The capture GPU and the Vulkan device must be the same
verified device, and a profile is advertised only after its exact encoder was
created and the color converter's self-check passed. See
[how profiles are probed](GPU_COMPATIBILITY.md#how-profiles-are-probed).

The server then constructs, in order, TLS identity, `SessionManager`,
`ClientManager`, the management service, the RTSP server, the webserver and
mDNS discovery, and waits for a shutdown signal. The daemon owns a private
runtime independent of the host user's login. Local management uses a dedicated
same-user D-Bus daemon, without service activation, and the same interface is also
registered on the real desktop bus when available, for existing clients and
the tray. Both transports reconnect without affecting streams. The tray
supervisor discovers the actual desktop and its optional notification/panel
services independently of the service runtime. Application environments retain
non-session settings from the user manager when available, with service settings
and per-application overrides taking precedence. A sandbox always has a private
runtime and never falls back to the host session bus. See [runtime setup](INSTALLATION.md#headless-setup).

## Client lifecycle

```mermaid
sequenceDiagram
  participant C as Client
  participant H as HTTPS API
  participant M as SessionManager
  participant R as RTSP
  participant K as Control stream
  C->>H: /launch (paired certificate)
  H->>M: initialize + launch (new authorization generation)
  M-->>H: compositor and application running
  C->>R: DESCRIBE, SETUP, ANNOUNCE
  R->>M: validated pending video/audio contexts
  C->>R: PLAY
  R->>M: start streams (or commit reconnect)
  C->>K: ENet connect, authenticated control
  K->>M: StartB opens audio/video start latches
  Note over C,K: streaming
  C--xK: disconnect or ping timeout: pause media, release input
  C->>H: /resume, then ANNOUNCE and PLAY again
  C->>H: /cancel (or application exits): one teardown
```

1. **Discovery and pairing.** Clients find the host through mDNS or manually.
   Pairing is approved by the host operator through the management operations
   (web interface, tray or `pyroshine pair`); trust is persisted in
   `state.toml` before it is published. See [Security administration](SECURITY_ADMINISTRATION.md).
2. **Launch.** An authenticated HTTPS `/launch` validates the request, creates an
   authorization generation and session keys, then initializes and launches the
   session: the compositor starts (with XWayland), and the application starts
   in its bubblewrap sandbox (`sandbox/`) with `WAYLAND_DISPLAY`, `DISPLAY`,
   `PULSE_SERVER` and a `PIPEWIRE_REMOTE` that never exists (see
   [audio path](#audio-path)).
   A Steam command without `pre_command` hooks is refused first while another
   Steam client of the user runs (`session/steam_instance.rs`), since Steam's
   single-instance hand-off would open the game on the host's desktop. For a
   Steam game, `session/steam_game.rs` then follows Steam's logs for the
   game's state (launching, updating, running, exited) for the management
   interface and `/serverinfo`; the sandboxed application itself is the Steam client.
3. **Negotiation.** RTSP DESCRIBE advertises the probed formats. ANNOUNCE carries
   the client's codec, chroma, dynamic range, resolution, FPS, bitrate, packet
   size, encryption and audio layout; it is validated and stored as a *pending*
   context. PLAY commits it by starting the stream workers.
4. **Streaming.** The control stream admits the authenticated peer. Its `StartB`
   opens the video and audio start latches, and media flows.
5. **Disconnect and resume.** Losing the control peer (ENet disconnect or the
   `[stream].timeout` ping deadline) pauses media delivery and releases its
   input, but keeps the application running. `/resume` starts a new
   authorization generation; the following ANNOUNCE and PLAY either fast-resume
   unchanged settings or reconfigure.
6. **Stop.** `/cancel`, application exit, a worker failure, a failed transition
   or service shutdown starts exactly one teardown.

## What an application sees

`sandbox::launcher::LaunchSpec` decides which files an application sees. Outside of
[profiles](PROFILES.md), and in a sandbox profile from before 0.27, that is the whole view
without layers. For the others `profiles::ProfileUpkeep` sets the fields.

| Field | Effect |
| --- | --- |
| `profile_home` | This folder is mounted over the user's home path; `/tmp` and `/dev/shm` are fresh |
| `view: View::Whole` | The whole disk, writable where the user may write (the default) |
| `view: View::Short` | The system's files, read-only; `/sys`; the private runtime folder and the entries of `/run` for name resolution and drivers; a `/run/lock` of its own; the profile's home; and the `extra` folders. Nothing else: not the user's home, other disks or Docker's socket. Needs `profile_home` |
| `folders` | Folders of the application's own, shown at other paths |
| `layers` | Shared folders with a folder of the application's own on top (`LayerMount`) |

`sandbox/view.rs` holds the short list. It takes what exists, so that it holds with
a merged `/usr`, with `/home` or `/opt` under `/var`, and on NixOS. An extra folder
that holds one of the sandbox's own mounts, such as `/home`, goes under them; every
other one goes on top, also below `/run/media`. The `hide` setting is applied last.
Its paths and the extra folders are compared without links, and a path is covered at every
place where the application would see it: where the disk has it, in an extra folder (also one
that is a link or in the user's home), and in a layer. An extra folder in a hidden one is not
shown.

A layer is an overlay mount with the `userxattr` option (`sandbox/layers.rs`).
Between fork and exec, the child that becomes `bwrap` enters a user and mount
namespace of its own, which maps only the user's ID to itself, and mounts each layer
on its own folder; `bwrap` then binds that folder where the application sees it. So:

- it needs neither bubblewrap's `--overlay` (Ubuntu 24.04 has 0.9) nor a helper with
  more privileges, and `bwrap` runs without capabilities, as it does without layers;
- the shared folder is never written, the host does not see the mount, and the mount
  goes away with the sandbox;
- files under the mount are out of the application's reach. Do not change the own
  folder or the work folder while the sandbox runs;
- a refused mount fails the launch (`LaunchError::Layers`). It never starts without
  the layer. So does an own folder that is a link or below one (`LaunchSpec::own_roots`).

`rename` of a folder that comes from the shared folder fails with `EXDEV`, a hard
link to a shared file copies it into the own folder first, and file systems mounted
inside a shared folder are not part of it. The kernel leaves a folder without
permissions in the work folder; `layers::remove_work_folder` deletes both.
`layers::supported` tries a layer once and gives the reason when it cannot be made.

### Controllers that come later

The sandbox's `/dev/input` starts empty. The device task (`sandbox/devices.rs`) sees a node appear in the
host's `/dev`, and asks the device helper (`sandbox/device_helper.rs`), a process in the sandbox's
namespaces, to mount it. The application may rename and replace everything in the sandbox's `/dev` and
`/run`, so the helper uses no path there:

- It opens the host's `/dev`, and the sandbox's `/dev` and `/dev/input`, before the application starts. Later
  it goes from these descriptors by name, and follows no link.
- A request has the kind and number of the device that the task saw, such as `c13:80`. The helper mounts the
  node only if it is that device.

### What keeps sessions apart

One session runs at a time. Its application must not reach the PC's desktop and services or the session
of another Pyroshine on the PC, nor leave something behind for the sessions after it. All of these run as
the same user in the same network, so what separates them is what the sandbox shows. A profile's
application is not trusted with anything outside of its profile. The host's (without a `profile_home`)
is trusted: it has the user's files, those of the profiles too, `/tmp`, the system bus and the control
groups. So is one with a sandbox profile from before 0.27 (`LaunchSpec::kept_apart` is not
set, see `ProfileRecord::is_kept_apart`): it has its own home, `/tmp` and `/dev/shm`, and the rest like the
host's.

| Resource | A profile | An application of the host, and with a sandbox profile from before 0.27 |
| --- | --- | --- |
| Other X servers: the desktop's, another Pyroshine's | Not shown. `/tmp/.X11-unix` is the sandbox's own, with its session's socket. The server does not listen at its abstract name, which every program could use; the session holds that name with a socket that does not listen (`session/x11_display.rs`), so that nobody else can pose as the server | The same |
| Other Wayland and sound sockets | Not shown. The runtime folder is the sandbox's own, with its session's Wayland socket and the session's own folder, where the sound server's socket is. That folder is new for each session and removed after it (`session/runtime_folder.rs`) | The same |
| The management socket, also of another Pyroshine | Not shown: no `/run/pyroshine-*` is | The same |
| uinput proxies, keyboard and mouse relay | No node that creates devices but its session's proxy (`sandbox/hostdev.rs`) | The same |
| The PC's keyboards and mice | No `hidraw` node whose report descriptor has a keyboard, keypad, mouse or pointer application (`hostdev::hides_raw_node`); a controller's nodes follow `host_gamepads`, also when it has a keyboard part. A node named under `devices` is bound whatever it is | The same |
| The PC's power state | A device made through the proxy has no power, sleep, suspend or restart key, no lid or dock switch and no SysRq key (`uinput_proxy::acts_on_host`), and the isolation rule takes the `power-switch` tag, by which logind chooses the devices it reads, from every device of a stream. The profile's system bus is empty, so it has no logind | The same, but with the PC's system bus |
| The ports of video, sound, control and microphone | Cannot be bound a second time: they have neither `SO_REUSEADDR` nor `SO_REUSEPORT` | The same |
| `/run` | Only what is listed in `sandbox/view.rs`: name resolution, the journal, drivers; with the whole view also other disks. Not the system bus (logind lets a user end all of their logins): the sandbox's init starts an empty one for the profile in its runtime folder (`user_manager::empty_system_bus`), since a program that finds none may fail where it would only find a service missing. Not systemd's services, among them the user lookup (it gives a program of the user the hash of their password), or Docker | All of it |
| Control groups | Read-only, but for its own. Where Pyroshine's is delegated, the user may freeze and kill the processes in all of them | Writable |
| `/tmp`, `/dev/shm` | Its own | The host's; a profile's own |
| `/run/lock` | Its own | The host's |
| System V shared memory, message queues | Shared. The session's X server runs outside of the sandbox and uses shared memory with its clients, so an IPC namespace would break their pictures | Shared |
| Abstract sockets of applications and the desktop, ports on the loopback address | Shared: there is one network namespace | Shared |

A profile's whole view still shows the rest of the disk, as the user sees it, with the sockets that are
outside of `/run`, such as LXD's in `/var/snap`. The short view does not.

Without the user lookup, programs in a profile find the user's name in `/etc/passwd`. If it is not there
(systemd-homed, a directory service), the profile gets a copy of that file with a line for the user
(`sandbox/launcher/users.rs`). Other such users have no name in a profile, and neither has the user's group.

In the place of every other X socket is `/dev/null`: an X server that the application starts, such as
Gamescope's, must not take a display number that is in use. For the same reason the lock files of X
servers are mounted on themselves in a sandbox that has the host's `/tmp`, so that they cannot be
removed. The device helper does that, since bubblewrap would not start when an X server ends just then;
whatever else is listed and can go away is bound with `-try`.

Pyroshine makes no file by a fixed name in `/tmp`: an application of the host could put a pipe or a link
there. The XWayland logs are in the service's runtime folder. The lock files of X displays have to be in
`/tmp`; one that is not a file is passed over, and a launch without a free number ends at once.

## Session lifecycle and negotiation

`session/manager.rs` owns the single optional session; `session/system.rs` builds
its `Initialized`, `Launched` and `Active` states. The application and
compositor outlive a client's *stream epoch*: a reconnect can keep the
application while resetting or replacing encoders and transport state.

- RTSP ANNOUNCE validates the requested formats and stores them as *pending*
  contexts; PLAY commits them by starting or reconfiguring the stream workers.
  Pending contexts never become active before PLAY, and a rejected request
  leaves the working stream unchanged.
- Each authenticated `/launch` or `/resume` starts an **authorization
  generation**. Only that generation's client address, keys and control peer
  can receive media or drive input; a `/resume` ends delivery to the replaced
  client at once.
- An unchanged reconnect keeps the video pipeline and audio sockets and resets
  sequencing and encoder state; a changed one reconfigures the compositor
  output and commits new resources before delivery resumes.
- The browser's **Play** page is a client of the same model, with a
  WebTransport endpoint instead of a network address.

The full contracts (transition table, negotiation invariants, keys and nonces,
input ownership, browser delivery) are in [Session lifecycle](SESSION_LIFECYCLE.md).
Use the [reconnect validation](reconnect-validation.md) matrix for changes here.

## Session ownership and shutdown

The manager's state is explicit: `Idle` (nothing owned; the only state that
accepts `/launch`), `Live` (a session plus its owned state or one in-flight
transition) and `Stopping` (one teardown task owns everything). Absence of
state never means idle.

- Transitions validate under the manager mutex, then run in a manager-owned
  task with the mutex released; a result commits only if its session epoch
  and transition are still current.
- Every worker registers a `lifecycle::WorkerGuard` before it starts and drops
  it last; media flows only after the client's `StartB`.
- Teardown has one owner. It stops the application's sandbox first, then the
  session's workers, and reports `Idle` only once the sandbox's init has
  exited, host cleanup has completed and every worker has joined: within 240 s
  for the application lifecycle and 250 s end to end (Game Mode). Missing a
  deadline, or a host command that cannot be confirmed stopped, is terminal:
  the service shuts down for its supervisor to restart it. A hook that exits
  non-zero is only logged.

See [Session lifecycle](SESSION_LIFECYCLE.md#session-ownership-and-shutdown)
for the states, XWayland and compositor-thread ownership, the teardown order
and its deadlines.

## Capture backends

A capture backend produces the frames a session streams; `session/capture/`
is the seam between it and the rest of the session. `SystemSession` selects a
backend when it initializes a session (`CaptureBackend`), creates it
(`CaptureSource`), launches it and waits for readiness, then uses the running
backend (`LiveCapture`) for the application's display, the capability report
and output-mode changes. Game Mode uses the session's own Smithay compositor.
Desktop Mode uses the signed-in desktop's native virtual display, with lifecycle and restoration owned
by a separately supervised user guard. PipeWire frames reach the same capture
admission path directly. See [Managed Desktop Mode](DESKTOP_MODE.md) for the
transaction, adapters, input and audio ownership.

- Every backend runs on a thread started by `start_capture_thread`, which
  registers its worker guard first, keeps the capture GPU alive until the
  thread has fully exited and stops the session when the thread ends.
- Every backend produces `ExportedFrame`s through the same admission channel,
  so import, conversion, encoding and transport are identical for all of them.
- Scene, focus, input injection, XWayland and the output stay inside the
  backend; the session layer never reaches into them.

See [Capture backends](CAPTURE_BACKENDS.md) for the contract, how existing
desktop and virtual-monitor capture differ, and what a new backend must add.

## Compositor and presentation

`session/compositor/` embeds a headless Smithay compositor on its own calloop
thread. It owns:

- the Wayland display, XWayland, and the virtual output (mode, refresh rate,
  scale, HDR state);
- scene, stacking, focus and Steam window classification (`focus.rs`,
  `x11_focus.rs`), following Gamescope's Steam focus model;
- cursor state (`cursor.rs`) and output scaling (`scaling.rs`);
- native `wp_color_management_v1` surface descriptions and scene color draws
  (`color_management.rs`, `color_management/`, `color_render.rs`);
- input injection into the Smithay seat (`input.rs`);
- capture eligibility, pacing and frame export (`capture.rs`, `state/`) into
  the shared capture contract (`session/capture/`).

`state.rs` holds the compositor's state, grouped by owner (pacing, capture
buffers, focus, XWayland, pen); `state/` has the steps of a capture and
`handlers/` the Wayland and X11 protocol handlers.

Capture pacing is per client epoch. With fixed pacing (every standard client)
the refresh timer is the only capture clock: each refresh deadline offers at
most one capture, independent of encoder completion. A client that presents on
a VRR display asks for presentation-driven capture (`clientVrrRequested`):
each latched buffer commit then opens a capture opportunity, rate-limited to
the negotiated FPS, and frame callbacks follow those flips. Nightjar's display
phase lock reports, forwarded by the control stream, steer the refresh timer
(or, under VRR pacing, a grid that flips wait for) so frames reach the client
just before its display latches
(see [display phase lock](PIPELINE_OPTIMIZATION.md#display-phase-lock)). Buffer releases,
frame callbacks and input continue even while capture is blocked. Each frame
carries its content time, from which the video stream derives the RTP
timestamp (see [capture pacing](PIPELINE_OPTIMIZATION.md#capture-pacing-and-source-timing)).

**Presentation.** Applications present through ordinary Wayland or X11 surfaces.

**Capture.** Capture visibility and input focus are separate decisions:

- *Direct export* hands the encoder the application's own DMA-BUF when it
  represents the entire visible scene, optionally with a cursor and Steam
  notification as late-composited layers.
- *Composition* renders the scene through GLES into a compositor-owned DMA-BUF
  pool and waits for completion before export.

Commits are latched only once their DMA-BUF has finished rendering, and color
descriptions and metadata (sRGB, BT.2020/PQ, scRGB) follow the captured source.
Direct PQ stays encoded; direct scRGB is converted by the encoder. Composition
normalizes HDR into PQ during the existing scene draw. XWayland without native
color declarations is SDR. See [native presentation](NATIVE_PRESENTATION.md). See
[Compositor](COMPOSITOR.md) for eligibility, cursor and Steam rules.

## Video path

```text
compositor capture ─ExportedFrame─▶ video-pipeline thread ─encoded frame─▶ packet task ─UDP─▶ client
   (admission credit)             import → convert/encode            packetize → FEC → encrypt → pace
```

**Admission.** `capture/admission.rs` gives the consumer receiver-driven
demand: one credit and one handoff slot. The compositor claims the credit before
any export or rendering. Two signals are independent:

- **Capture admission** says whether the pipeline can accept another scene.
- **Buffer consumption** (`consumed`) says whether the GPU has finished reading
  the source.

Releasing a source buffer never creates a second admission credit, and paced
sending never retains a source buffer after GPU consumption. Every
`ExportedFrame` also holds a `SourceLease` (a strong DMA-BUF reference) so its
descriptors stay valid while queued, imported or read. Epoch changes reject old
completions without replenishing demand. See
[Capture pipeline](PIPELINE_OPTIMIZATION.md).

**Encoders.** `stream/video/format.rs` treats codec, chroma, bit depth,
transfer, primaries, matrix, range and HDR as independent negotiated properties.

| Backend | Formats | Path |
| --- | --- | --- |
| Conventional (`pipeline/conventional.rs`, `pipeline/convert.rs`, `pipeline/backend.rs`) | H.264, HEVC, AV1 via Vulkan Video (Pixelforge), VA-API (`pipeline/vaapi/`) or NVENC (`pipeline/nvenc/`) | DMA-BUF import → compute conversion (with optional cursor/notification layers) into the encoder's input (a Vulkan image, an imported VA surface or a CUDA-imported Vulkan buffer) → asynchronous encode with bounded in-flight frames → rate-control padding removed (`pipeline/padding.rs`) → HDR SEI/OBU metadata on keyframes (`pipeline/hdr_sei.rs`) |
| PyroWave (`pipeline/pyrowave.rs`, `pyrowave.rs`, `pyrowave/`, `pyrowave_protocol.rs`) | Intra-only wavelet codec, 4:2:0/4:4:4, SDR/HDR10 | DMA-BUF import into a PyroWave-owned Vulkan device on the same GPU → GPU scale, color transform and encode → one frame at a time through send completion |

`pipeline/mod.rs` owns the encoding thread and the order of encoder *epochs* on
it; each codec path is one epoch type with a loop that serves commands,
receives one capture and submits it. `pipeline/conventional/consumer.rs` and
`pipeline/pyrowave/consumer.rs` hold the packet side of each path. What both
share has one module: credits, client demand, epoch activation, overlays and
failure handling. A conventional
epoch also tracks what it owes the client after a loss (`pipeline/recovery.rs`).

Conventional encoders sit behind `ConventionalEncoder` (`pipeline/backend.rs`)
and share everything after the encoded packet. Each profile keeps the encoder
it was probed with for the server's lifetime. PyroWave (`bitStreamFormat` 3)
is a separate codec with no CPU or alternate-codec fallback. Input
ownership between drivers and frame-failure recovery are in
[Capture pipeline](PIPELINE_OPTIMIZATION.md#encoder-backends-and-input-ownership).

**Transport** (`stream/video/transport/`). It never touches GPU resources: a
batch carries the frame credit that its release returns to the pipeline.
`packetizer.rs` keeps Moonlight's RTP/NV framing, Reed-Solomon
FEC covers plaintext shards before optional per-shard encryption (AES-GCM, or
the ChaCha20-Poly1305 that a client picked, `stream/cipher.rs`),
`delivery.rs` owns the `video-tx` thread and the client's endpoint, and
`gso_socket.rs` sends with UDP GSO. PyroWave frames are paced across a
bitrate-derived window and never faster than the host's Ethernet link. See
[transport ownership](PIPELINE_OPTIMIZATION.md#transport-ownership-and-outcomes)
and [PyroWave pacing](PYROWAVE.md#transport-pacing-and-diagnostics).

**Diagnostics.** With `[stream.video] log_stats`, the pipeline emits five-second
capture, cadence, pipeline, transport, import and process summaries
(`stream/video/diagnostics.rs`). See
[Streaming diagnostics](LONG_SESSION_PERFORMANCE.md).

## Audio path

```text
application ─PulseAudio protocol─▶ pulse-server thread ─PCM─▶ audio-encode thread ─▶ audio packet task ─UDP─▶ client
                                   (sink, resampling)        Opus → optional encryption → RS FEC
```

`stream/audio/pulse_server/` is an embedded PulseAudio-compatible server whose
socket is passed to the application as `PULSE_SERVER`. Native PipeWire clients
ignore that variable, and SDL3 (with SDL2 through sdl2-compat) and OpenAL Soft
prefer PipeWire, so the sandbox's `PIPEWIRE_REMOTE` names a socket that never
exists: they fail to reach the user's PipeWire, whose devices are the host's,
and fall back to PulseAudio. It mixes and converts
application streams into the negotiated layout (stereo, 5.1, 7.1 or 7.1.4). The
encoder produces Opus packets of the negotiated duration (5 or 10 ms), or packs
the samples into PCM packets for a client that asks for lossless sound (`pcm.rs`),
and encrypts the payload in place when that is negotiated: with Moonlight's AES-CBC, or
authenticated for a client that asks for it (`stream/cipher.rs`). Each RTP packet
contributes to two parity rows before it goes to the UDP sender. Every fourth
packet completes the rows, which use Moonlight's fixed audio coefficients.
Opus bitrate is bounded by Moonlight's 1400-byte audio packet
limit. While the client's video reports show loss, a client that takes repeats gets
each data packet twice (`redundancy.rs`), and the video encoder's budget shrinks by
as much. Encoding is in `encoder.rs`, RTP packets and parity in `rtp.rs`, and
endpoint discovery and sending in `delivery.rs`. Reconnects follow the epoch barrier described under negotiation.

The client chooses the layout; the Opus bitrate comes from
`[stream.audio] quality` (see [audio quality](CLIENT_INTEGRATION.md#audio-quality)).
The server's single Pulse thread serves every client, the capture clock and
reconfiguration, so no client may hold it: a receive pass reads at most
256 KiB before others get a turn. Nor may they use the server up: there are at most 128
connections and 256 streams, a stream buffers at most 4 MiB, and once the unread replies of all
clients exceed 64 MiB, a client with more than 1 MiB of them is dropped. So is one with more than 1 MiB once the server
keeps 256 MiB for all of them, with the sound that waits and requests that are not complete.

## Control and input path

`stream/control/` runs the GameStream control protocol over ENet (UDP). After
peer authorization it decrypts control messages and dispatches:

| Message class | Destination |
| --- | --- |
| Keyboard, text, mouse, scroll, touch, pen | Compositor input channel, injected into the Smithay seat with the compositor's focus |
| Controller arrival, state, touchpad, motion, battery | `control/input/gamepads.rs` (the `gamepad-input` thread, one `slot.rs` per controller) → uhid virtual pads (`control/input/virtual_pad/`) |
| `StartB`, IDR requests, reference-frame invalidation, FEC status | Stream start latches and the video stream handle |
| Ping | Active-peer liveness (`[stream].timeout`) |

Feedback flows back over the same channel: rumble, trigger effects, LED and
motion-enable requests from virtual controllers, and HDR mode and metadata from
the video stream.

Virtual controller family follows `[stream.control.gamepad] emulation`:
Xbox/Elite, PlayStation (including DualSense Edge), Nintendo, native Valve or 8BitDo models. Steam
Input routing on the host is separate from virtual-device delivery. See
[Compositor](COMPOSITOR.md#steam-classification-and-input) and
[native controllers](NATIVE_CONTROLLERS.md) and [DualSense Edge](DUALSENSE_EDGE.md).

## Configuration and persistent state

| Data | Location | Owner |
| --- | --- | --- |
| Server configuration | `config.toml` (`$XDG_CONFIG_HOME/moonshine/` by default), read once at startup | `config.rs` and the owning subsystem's config type |
| TLS identity | `cert.pem`, `key.pem` (default `~/.config/moonshine/`) | `tls.rs` |
| Server UUID and paired-client trust | `state.toml` in the data directory (default `~/.local/share/moonshine/`) | `state.rs`, `clients.rs`; atomic replacement through `durable.rs` |
| [Profiles](PROFILES.md) | Records in `state.toml`, with a copy in `profiles.toml`; files in `profiles/`, `profile-layers/` and `profile-icons/` beside it | `profiles.rs` |
| Application IDs and visibility choices | `library.toml` beside `state.toml` | `app_scanner/identity.rs`; atomic replacement through `durable.rs` |
| NVIDIA's TrueHDR runtime, if the administrator downloaded it | `truehdr/<version>/` beside `state.toml` (can be downloaded again) | `true_hdr_runtime.rs` |
| Last successful scan results, rendered box art | `library-cache.json` and `boxart/` in `$XDG_CACHE_HOME/moonshine/` (regenerable) | `app_scanner/service.rs`, `app_scanner/artwork.rs` |
| Negotiated stream properties | RTSP ANNOUNCE, per stream epoch | `rtsp/announce.rs`, session manager |
| Diagnostic switches | `MOONSHINE_*` environment variables | Individual subsystems |

Configuration has three stages (`config.rs`), and services are built only from
the last:

1. `Config` is what the file says: user-editable and not yet checked.
2. `ValidatedConfig` exists only for settings that passed `Config::validate`,
   with paths expanded.
3. `RuntimeConfig` adds `HostCapabilities`, what the startup probes found:
   codec profiles, HDR, and the encoder backend of each profile. It is never
   written back.

Configuration is not reloaded at runtime. Each subsystem receives its own typed
config section when the session manager or server is constructed. The web
interface edits the file through the management
[configuration store](MANAGEMENT_ARCHITECTURE.md#configuration-store), which
only reports that a restart is required. Client-chosen
properties (resolution, FPS, bitrate, codec, chroma, HDR, audio layout) are
negotiated per session, not configured. The application receives
`MOONSHINE_CLIENT_WIDTH`, `MOONSHINE_CLIENT_HEIGHT` and
`MOONSHINE_CLIENT_FRAMERATE`. See [Configuration](CONFIGURATION.md) and
[Security administration](SECURITY_ADMINISTRATION.md).

Accepted HTTP, HTTPS and RTSP connections run in bounded, cancellable tasks
(`ingress.rs`) that hold a global shutdown delay token and apply TLS-handshake,
request-header, native-API-body and RTSP-framing deadlines. A failed `accept`,
for example without a free file descriptor, is tried again instead of stopping
the server. Each listener bounds its connections, and any one address to a
quarter of them. On the GameStream HTTP and HTTPS
listeners a new connection over either bound replaces the longest-idle
connection (no request in progress, no socket I/O for two seconds) instead of
being refused: Moonlight iOS opens a new connection for every request and
leaves the previous one idle in keep-alive. Pairing trust changes are serialized,
written atomically and synced before they take effect; revocation drains
in-flight launch/resume/cancel requests and stops the active session. Nothing is
read from a client while a request holds revocation back (`authorization_gate`).

## Application catalog

`app_scanner/` owns what clients are offered. The `library` thread runs every
scanner, follows launcher metadata with inotify and a periodic check, and
publishes immutable `CatalogSnapshot`s. `/applist`, `/appasset` and `/launch`
read the snapshot current when the request starts, and `/launch` copies the
chosen entry into the session, so a refresh never reaches a running session.
IDs stay stable across rescans, renames and restarts (`library.toml`).

```text
launcher metadata ──inotify / periodic fingerprint──► library thread
  (manifests, pga.db,                                  scan changed sources (units)
   library JSON, .desktop)                             reconcile + identities + visibility
                                                       ──watch──► CatalogSnapshot (Arc)
                                                                   ├─ webserver: applist, appasset, launch
                                                                   └─ management: library page and its events
```

See [Application catalog](APPLICATION_CATALOG.md) for failure handling, change
detection, identities, reconciliation and box art.

## Management

`management/` is the one control surface over the running server. Its
operations (`management/ops.rs`) call the existing owners; two transports
expose them, and the contract crate (`moonshine-management`) is shared by
both:

```text
browser (any device)                     pyroshine (service)
  web/ (React)  ──────── HTTP/SSE ──▶ web/   ─┐
                                               ├─ ops ── SessionManager, ClientManager,
pyroshine tray/pair/web/diag/open              │         config store, Library, history,
  ── local bus: methods, signals ────▶ dbus.rs┘         updates, telemetry
                                         hub ◀── follow_* tasks (state changes)
```

- The web transport listens on its own address (`[management]`, default
  `127.0.0.1:47990`), never on the GameStream ports, and requires an
  administrator session plus same-origin and CSRF checks.
- The D-Bus transport (`io.github.karsyboy.Pyroshine`) admits only the
  service's Unix user, on a private daemon-owned bus with an optional desktop
  bridge. It is optional: the server streams without it.
- The tray is a separate child process (`src/tray/`) that opens web pages and
  shows notifications; it owns no streaming resources.
- Telemetry, findings, session history and support bundles read published
  statistics off the media path; nothing on a media path waits for them.

See [Management architecture](MANAGEMENT_ARCHITECTURE.md) for every operation,
authentication, the event hub, status derivation, the configuration store,
telemetry, history, updates and the tray.

## Architectural invariants

Changes must preserve these properties unless a task explicitly redesigns them:

- One session at a time, with one teardown owner and a bounded teardown
  deadline. Absence of state never means idle.
- Pending stream contexts are never the active configuration before PLAY; epoch
  barriers keep old frames, packets, keys and input out of a new stream.
- Negotiation either produces the requested format or fails; no silent codec,
  chroma, depth, range or software fallback.
- Capture admission, GPU buffer consumption and descriptor ownership are
  independent signals; never merge them.
- Capture and encode use the same verified GPU; no cross-device path.
- FEC covers plaintext shards; encryption follows per shard.
- Hot paths (capture, conversion, encoding, packetization, pacing, input) avoid
  extra copies, blocking I/O, unbounded queues and per-frame logging. Existing
  GPU completion waits are ownership requirements.
- Native boundaries (Vulkan, DMA-BUF descriptors, PyroWave, uhid) keep
  narrow `unsafe` scopes, explicit ownership and child-before-parent cleanup.
- The management interface observes and calls the owning components; it never
  holds session, pairing or trust state of its own, and nothing on a media path
  waits for it (history writes included). The server streams unchanged without
  a browser, the tray, the D-Bus name or the web listener.
- Management access is authenticated per transport: D-Bus by Unix
  user, the web interface by administrator session plus same-origin and CSRF
  checks. A loopback address or a paired client certificate never grants it.
- Catalog refreshes never reach a session: launches copy their entry, request
  handlers read one immutable snapshot, and the library worker takes no
  session locks. Application IDs, once offered, do not change.

## Where to go next

| Topic | Guide |
| --- | --- |
| Session states, negotiation, authorization, browser clients and teardown | [Session lifecycle](SESSION_LIFECYCLE.md) |
| Application discovery, IDs and box art | [Application catalog](APPLICATION_CATALOG.md) |
| Management operations, web and D-Bus transports, telemetry and the tray | [Management architecture](MANAGEMENT_ARCHITECTURE.md) |
| Capture backend contract, frame contract and future capture modes | [Capture backends](CAPTURE_BACKENDS.md) |
| Scene eligibility, cursor, late composition, Steam focus and input | [Compositor](COMPOSITOR.md) |
| Capture admission, encoder input ownership, failures and transport | [Capture pipeline](PIPELINE_OPTIMIZATION.md) |
| GPU probing and encoder requirements | [GPU compatibility](GPU_COMPATIBILITY.md) |
| PyroWave dependency, negotiation, color, FEC, pacing and GPU matrix | [PyroWave](PYROWAVE.md) |
| PyroWave record framing and the authenticated bandwidth probe | [PyroWave compatibility](PYROWAVE_COMPATIBILITY.md) |
| Protocol extensions clients rely on | [Client integration](CLIENT_INTEGRATION.md) |
| Native color descriptions and Wine/Proton setup | [Native presentation](NATIVE_PRESENTATION.md) |
| Native controller identity and report mapping | [Native controllers](NATIVE_CONTROLLERS.md), [DualSense Edge](DUALSENSE_EDGE.md) |
| Existing-desktop takeover | [Desktop Mode](DESKTOP_MODE.md) |
| Measurements, diagnostics and reconnect acceptance | [Benchmarking](BENCHMARKING.md), [Streaming diagnostics](LONG_SESSION_PERFORMANCE.md), [Reconnect validation](reconnect-validation.md) |
| Test tiers and hardware tests | [Testing](TESTING.md) |

A successful build, loader probe or loopback benchmark does not prove
presentation, client decode, Steam behavior or physical-link performance.
Record tested hardware, clients and unperformed checks with new validation.
