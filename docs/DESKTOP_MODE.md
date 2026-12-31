# Managed Desktop Mode

Desktop Mode streams the existing signed-in Wayland desktop. It creates one
virtual display at the client's resolution and refresh rate, moves the desktop
onto it by disabling the other outputs, and restores the saved display
configuration when the session ends. Existing applications stay running.
Window positions after restoration depend on the desktop compositor.

Desktop Mode leaves [controller touchpad input](NATIVE_CONTROLLERS.md#use-a-controller-touchpad-as-a-mouse)
to the desktop. Use a virtual controller with a touchpad and configure pointer
behavior in the desktop's input settings. The Game Mode touchpad shortcut has
no effect here.

This implementation has native KDE Plasma and GNOME adapters. It requires the
compositor capabilities detected by `pyroshine desktop status`; other desktops
are refused with a reason. Wayland has no common protocol for this combination
of virtual-output creation and display management. Shared policy and recovery
are desktop independent; adding another compositor requires an adapter.
No virtual-display kernel module is used.

## Enable and use

Install Pyroshine normally, including its user service
`pyroshine-desktop-guard.service`. Sign in to exactly one Wayland session as the
same user that runs Pyroshine. PipeWire and a PulseAudio-compatible control
server (normally `pipewire-pulse`) must be running for desktop audio. The guard
reaches that server through its socket on this PC: the one that `PULSE_SERVER`
names, else `native` in `$PULSE_RUNTIME_PATH` or `$XDG_RUNTIME_DIR/pulse`, else a
system-wide PulseAudio. A `PULSE_SERVER` on the network is refused, and
PulseAudio's `client.conf` is not read.

```toml
[desktop]
enabled = true
title = "Desktop Mode"
input = true
audio = true
disconnect_grace_secs = 30
```

Restart Pyroshine after changing configuration. On the host, run:

```sh
pyroshine desktop status
pyroshine desktop authorize
```

Authorize remote keyboard and pointer access in the host consent dialog. This
input-only authorization does not change displays. The web interface's
**Settings → Desktop Mode** page also provides **Authorize remote input**. Permission can be requested again when the host
revokes it. `input = false` permits viewing without an input portal session.

Select **Desktop Mode** in the streaming client. If a device does not list it, [choose who sees
it](MANAGEMENT.md#choose-who-sees-desktop-mode). Games selected from the library
continue to use their isolated Game Mode session. A Desktop Mode launch does
not execute application commands or hooks. The first implementation uses SDR,
fixed refresh, a per-client UI scale (initially 100%), an embedded cursor and
direct PipeWire DMA-BUF capture. A client that asks for HDR still connects: the
stream keeps its negotiated HDR-capable format and carries the desktop's SDR image.
Conventional encoders initially signal SDR for this known SDR source, rather
than enabling HDR until the first frame arrives.
KWin creates the client's mode with CVT reduced blanking, so the virtual output
can run slightly off the requested rate (for example 115.886 Hz for 116 Hz);
Pyroshine accepts KWin's mode within 1 % of the requested rate.
It refuses incompatible modes or buffers rather than scaling a physical monitor.
The compositor chooses how existing windows migrate to the remaining output.

On KDE, change **Scale** for **Pyroshine Desktop Mode** in the desktop's
**Display Configuration** and select **Apply** while streaming. Fractional and
integer scaling enlarge icons and text without changing the captured pixel
resolution. Pyroshine preserves that choice while enforcing physical-display
takeover, and input coordinates follow the compositor's scaled EIS region.
Pyroshine remembers the chosen scale separately for each paired client and
applies it on future launches, including after a server or host restart.
Same-client reconnects and resolution/rate changes retain the current scale.
If a different paired client resumes the retained desktop, its saved scale is
applied; a client without a saved preference starts at 100%.
Restoration uses the original physical displays' saved scales.

Preferences live in `$XDG_STATE_HOME/moonshine/desktop-preferences.json`
(normally `~/.local/state/moonshine/desktop-preferences.json`), separately from
the recovery journal. The key is the client's verified pairing certificate,
so changing its name or network address does not reset the scale. A new
certificate gets a new preference. Local diagnostic probes have no client
identity and do not overwrite these preferences. Changes are saved while the
virtual output is active and once more before restoration. A preference write
failure is logged and never blocks monitor recovery. Both native adapters apply
the saved scale; unsupported scale/mode combinations are refused by the desktop.

With `audio = true`, desktop playback moves to an owned streaming sink, including
new playback streams. The client hears desktop sound while local speakers are
silent. On exit the saved default output and surviving streams' destinations
are restored, using an available output if a saved audio device is missing.
With `audio = false`, playback routing stays local.

A client that sends its microphone ([`[stream.audio] microphone`](CONFIGURATION.md#streamaudio))
appears as the **Pyroshine client microphone** input for the session's
lifetime, whatever `audio` is set to. It does not become the default input;
select it in the application or the desktop's sound settings. It is removed
with the session, so there is nothing to restore.

A lost controlling connection starts `disconnect_grace_secs` (0–86400 seconds).
An authenticated reconnect before expiry cancels that deadline. Changed client
modes prepare and validate a replacement output before switching. **End Session**
or **Restore desktop** restores immediately, without waiting for the grace
period. Unauthenticated protocol activity cannot extend takeover.

## Recovery

The independently supervised guard owns native outputs, audio routing and a
private recovery journal. It survives termination of the server's service.
Loss of the server process or its capture-worker ownership connection triggers
restoration. Guard restart replays a journal only in the same graphical login,
identified by user, boot, logind session and Wayland socket identity. A journal
from a login that has ended (a previous boot or a session confirmed absent
by logind) is not replayed. A socket's path and inode may be reused by a new
login; a logind communication failure is not proof of logout. Old journals
without a session ID still use the socket identity check. The ended login's
virtual outputs died with that compositor. The guard restores the saved default audio output,
moves the journal to `desktop-recovery.ended.json` beside it and returns to
idle. A journal from another login that is still running keeps recovery
required.

To restore the desktop by hand:

1. In the web interface, open **Settings → Desktop Mode** and select
   **Restore desktop**. The page also reports incomplete recovery. **Home**
   links there while Desktop Mode waits for a reconnect or could not restore
   the displays.
2. If the server is not running, run this on the host as the streaming user
   instead (the guard does the work):

   ```sh
   pyroshine desktop restore
   ```

3. If saved monitors are disconnected, the available displays recover and the
   journal is kept. Reconnect the missing monitors and restore again.

Desktop Mode cannot start again until recovery is confirmed. Once all streaming
workers and resources are released, Game Mode can start independently even if
the desktop journal still needs recovery. The recovery status remains visible
in Desktop Mode settings. If no physical output is available, the guard keeps its virtual
output while it can, rather than removing the last usable image. Exact window
placement is not journaled.

Inspect the guard independently:

```sh
systemctl --user status pyroshine-desktop-guard.service
journalctl --user -u pyroshine-desktop-guard.service -b
```

Restart the guard after changing compositor capabilities. After an upgrade
the server restarts an idle guard (one holding no Desktop Mode lease) still
running the replaced executable when Desktop Mode next starts; a guard with a
lease keeps running until its session ends. Stopping it attempts restoration first. During compositor logout or
a compositor crash, its virtual outputs may disappear before restoration can
run; the next graphical login uses the desktop's persisted display settings.
A journal from another login is retained and reported, never blindly applied.

For a source build, install the user unit following
[Install your build](BUILDING.md#install-your-build). The main server command can create a separate
transient user unit using its own executable when the installed unit is absent.
The standalone `moonshine-desktop-probe` needs the guard installed or already
started with the server executable. Use `--status` to query the running guard
without starting a service or changing displays. Without `--status`, the probe
performs a real takeover and restores afterward (1920×1080 at 60 Hz by default).

```sh
moonshine-desktop-probe --status
moonshine-desktop-probe --width 2880 --height 1920 --fps 120 --duration 10 --timings --json capture.json
# Repeat the same workload using implicit synchronization:
moonshine-desktop-probe --width 2880 --height 1920 --fps 120 --duration 10 --timings --implicit-sync --json capture-implicit.json
```

Capture reports include the requested mode, the guard's observed native mode
(`null` if the desktop does not report it), PipeWire's rational rate/ceiling, format/modifier,
plane count, actual pool, sync mode and first completed frame. Delivered FPS is
measured separately and can be lower on idle desktops. `--timings` adds bounded
histograms for callback time, producer-ready delay, acquire-to-publish delay and
consumer hold duration. Percentiles are logarithmic bucket upper bounds in µs;
maxima are exact. Timing collection is disabled during ordinary sessions and
adds measurement overhead when enabled. The existing pipeline benchmark's
`frame_age` distribution covers content timestamp through final socket submission;
the capture-only probe does not measure encoding or transport.

The implicit override affects this diagnostic probe only. Normal capture probes
explicit timeline synchronization on the selected GPU, negotiates it only when
the producer supports it, and reopens an implicit-only candidate after setup
failure. Neither mode permits CPU video buffers or another GPU.

## GPU and codec selection

Desktop Mode uses its compositor's GPU for capture, conversion and encoding.
Set `desktop.gpu` only to identify that GPU explicitly; `desktop.encoder`
selects conventional encoders independently of `stream.video.encoder`.
The server probes the desktop device before preparing its virtual output.
The Game Mode startup advertisement remains global for stock Moonlight;
RTSP validates the selected desktop session's actual codec profiles. A client
that requests an unsupported profile must select another codec or chroma
format. The browser offers its ordered decoder profiles; the server selects
from the live desktop GPU's probe after capture launch (or from the retained
probe on resume). It negotiates SDR because the capture supplies SDR pixels.
The browser's Play settings do not infer Desktop Mode's optional PyroWave
support from Game Mode. If an explicitly chosen codec or chroma is unavailable,
the server refuses it and restores a newly launched desktop; it does not
silently change that choice. Game Mode still uses the startup probe.

## Ownership and adapters

`moonshine-core/src/desktop/` holds lifecycle-only control; capture and input are
in `session/capture/portal/`:

| Concern | Code |
| --- | --- |
| The transaction: prepare, commit, restore, recover | `desktop/guard.rs` |
| Recovery journal and the login it belongs to | `desktop/guard/journal.rs` |
| Socket, caller checks and service loop | `desktop/guard/{requests,process,server}.rs` |
| KDE and GNOME adapters | `desktop/native.rs`, `desktop/native/` |
| Desktop audio routing: finding the sound server, its connection and what it lists | `desktop/audio.rs`, `desktop/audio/{server,connection,info}.rs` |
| Saved scales, reconnect grace | `desktop/{preferences,grace}.rs` |
| Consent, PipeWire negotiation and the capture thread | `session/capture/portal/{setup,negotiate,capture_loop}.rs` |
| Portal revocation, screen lock and remote input | `session/capture/portal/{watcher,input}.rs` |

The guard snapshots
before mutation and persists each owned resource before native creation. It
prepares an output while physical displays remain enabled. The capture worker
validates native size/rate, importable frames and authorized input devices
before publishing capture readiness and the session's codec mask.
The first valid PLAY (or the equivalent browser start) commits the sole virtual
display and audio routing. Until then physical outputs remain enabled, frames
are not delivered and input is suspended. The negotiated mode may replace the
prepared output; the guard resolves its identity before another virtual is
created. Input coordinates are verified against the committed virtual region
before media workers start. An abandoned or rejected negotiation follows the
existing rollback and timeout paths. Diagnostic capture probes still perform
an immediate takeover because they have no RTSP negotiation.

The guard's bounded same-user Unix socket carries administrative messages only.
Frames travel directly from the native compositor through PipeWire to capture
admission and the existing encoder. Retired capture streams keep their buffers
until GPU consumers release them. No per-frame IPC passes through the guard.

KDE uses pinned output-device, output-management and screencast Wayland
protocols, including custom modes and output priority. Discovery prefers the
output registry and otherwise uses classic per-output globals; both require
management/device capabilities sufficient for complete mode and topology recovery. GNOME uses Mutter's
native ScreenCast platform virtual monitors and temporary DisplayConfig changes,
including logical mirror groups and layout mode. Both snapshots include mode,
position, scale, transform, primary/priority and exposed color state. The guard
reconciles stable output identities on recovery and verifies observed settings.
KWin virtual outputs cannot be disabled through output configuration: recovery
first restores physical displays with the owned output still live, then closes
its owner and verifies the final topology. GNOME likewise avoids disabling a
live platform virtual monitor through DisplayConfig. If no physical image is
active, the guard enables and verifies a temporary physical output alongside
the owned virtual monitors, then closes their ScreenCast producers and waits
for removal before replaying the complete saved layout. If no physical
output is available or removal is not confirmed, recovery retains its
journal. Replacement waits for old capture buffers to drain and disconnects
the old PipeWire consumer before closing its native producer owner. GNOME
keeps the replacement image active before retiring the previous producer,
then applies the sole-output layout. PipeWire format negotiation may
briefly report the initial 60 Hz mode; readiness waits for the requested mode
within its existing deadline.

Native APIs are capability checked; compositor updates may require adaptation.

Remote input uses a separate RemoteDesktop portal and EIS session. Its restore
token is `desktop-input-restore-token`; old monitor-selection grants are not
reused. Revocation, session lock or input transport failure stops Desktop Mode
and restores. Display changes can temporarily pause or replace EIS devices;
input is suppressed until the authorized devices and the virtual display's
region are ready again, for at most three seconds. Repeated partial updates do
not extend that deadline, and held keys/buttons are not replayed on replacement
devices. Controllers use the same uhid virtual pads as Game Mode.

KDE's EIS region physical scale also identifies the virtual output after a UI
scale change: its logical size, multiplied by that factor, must describe the
captured pixel mode (allowing logical-pixel rounding). An arbitrary sole region
cannot substitute for a missing managed output.

The virtual output always has the stream's size and lies at the desktop's
origin; Desktop Mode refuses a [size change during a stream](CLIENT_INTEGRATION.md#another-size-or-frame-rate-during-a-stream).
A pointer or touch position in the picture is therefore the same relative
position in that region, with no letterbox to account for.

## Validation

Automated tests cover per-client scale persistence/isolation, quick Stop,
same-client and different-client resume, replacement modes and preference-write
failures, as well as durable snapshots before mutation, prepare/commit faults,
failed restoration, helper restart, missing monitors and reconnect, stale
leases/deadlines, capture-owner loss, grace expiry, configuration and management
protection. These tests use an injected platform; passing them does not validate
real compositor protocols or GPU capture. Audio takeover, restoration, a sound
server that restarts and refused commands are tested against a sound server
inside the test process, not against PipeWire or PulseAudio.

The opt-in KDE capture test adds one virtual output, checks 2880×1920 at
120 Hz (within native timing rounding), applies 125%, 175%, 200% and 100% UI
scales while checking that capture stays at 2880×1920, then removes it and
verifies the original topology. Physical monitors remain enabled:

```sh
MOONSHINE_TEST_DESKTOP=1 cargo test -p moonshine-core \
  desktop::native::kde::tests::native_120hz_capture_and_owner_cleanup_on_kde \
  -- --ignored --exact --nocapture
```

It does not validate full takeover, input, audio, reconnects or GNOME.

A separate test temporarily disables physical monitors for five seconds and
receives frames with authorized input, without injecting events. Run it only
when a brief desktop takeover is acceptable, after authorizing remote input:

```sh
MOONSHINE_TEST_TAKEOVER=1 cargo test -p moonshine-core \
  session::capture::portal::takeover_tests::managed_takeover_keeps_input_across_output_changes \
  -- --ignored --exact --nocapture
```

This opt-in is also required before the hardware runner selects the test. It
checks host capture/input continuity and restoration; client playback, audio
and reconnect acceptance remain separate.
Before declaring either desktop supported for release, run this matrix on
physical KDE and GNOME hosts with a real streaming client:

| Case | Required result |
| --- | --- |
| One monitor and several open apps | Client-sized virtual output only; existing desktop and apps remain usable remotely |
| Several monitors, mixed scales/rotation, mirrored displays | All physical outputs disabled during takeover; saved topology, primary, modes and exposed color state restored |
| KDE Display Configuration scale changes during streaming | Apply changes icons/text at 125%, 175% and 200%; pointer remains aligned, stream pixel resolution unchanged, original physical scales restored on exit |
| Per-client scale after Stop, restart and reconnect | Each paired client recovers its own scale; changed-size/rate reconnect preserves it; diagnostic probes do not overwrite client preferences |
| Input consent, denied consent, revoked consent and lock | Readiness only with requested input available; denial/revocation/lock rolls back |
| Audio already playing, new playback, removed audio device | Remote-only audio, then restored destinations/default or a working fallback |
| Same-mode and changed-size/rate reconnect | Grace cancelled only by authenticated control; replacement validated before switch; no old frames/resources survive |
| Disconnect, zero grace, grace expiry, explicit Stop | Correct deadline; Stop restores immediately; Streaming Idle follows verified resource cleanup; unresolved desktop recovery stays recorded |
| Server SIGTERM, server SIGKILL, capture-worker failure, guard SIGKILL | Independent recovery; restart replays only the matching graphical login |
| Monitor unplug/replug during takeover and restoration | No false resource cleanup; recover available monitors, retain recovery record until complete |
| Unsupported compositor/API, several Wayland logins, GPU mismatch | Clear refusal before destructive takeover; games still use their existing path |
| Repeated takeover/reconnect/restore cycles | No accumulated PipeWire streams, native outputs, sinks, modules, FDs or child units |

Record compositor versions, GPU/driver, client, negotiated modes, restored
settings and cases not executed with the change's validation results.
