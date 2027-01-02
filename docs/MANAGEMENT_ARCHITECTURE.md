# Management architecture

How the web interface, the tray and the `pyroshine pair`/`web`/`diag`/`open`
commands manage a running server. Using them is described in
[Web interface and tray](MANAGEMENT.md); the frontend's layout is in
[web/README.md](../web/README.md). Paths are relative to `moonshine-core/src/`.

## Operations

`management/` is the one control surface over the running server. Its
operations (`management/ops.rs`) call the existing owners. The web interface
exposes nearly all of them, and D-Bus [the few](#d-bus-transport) that the tray and
the commands need; the contract (`moonshine-management`) is shared by both:

```text
browser (any device)                     pyroshine (service)
  web/ (React)  ──────── HTTP/SSE ──▶ web/   ─┐
                                               ├─ ops ── SessionManager, ClientManager,
pyroshine tray/pair/web/diag/open              │         config store, Library, history,
  ── local bus: methods, signals ────▶ dbus.rs┘         updates, telemetry
                                         hub ◀── follow_* tasks (state changes)
```

| Operation | Owner and path |
| --- | --- |
| End session | `SessionManager::stop_session`, the same teardown as `/cancel` (behind the authorization gate) |
| Approve / reject pairing | `ClientManager` pending requests; the approval token (`request`) must match the shown request, and the PIN is decimal, at most 16 digits |
| Revoke client | `ClientManager::revoke_and_stop_session`, shared with a client's own HTTPS `/unpair`. Nothing on the plain HTTP port revokes: applications in a session reach it |
| Client permissions | `ClientManager::set_permissions`: saves, then applies to the running session under the manager lock |
| Client stream settings | `ClientManager::set_settings`: saved per certificate; `Webserver::grant_options` adds them to the client's next launch or resume, and negotiation reads them from its authorization |
| Who has Desktop Mode | `ClientManager::change_settings`: this one setting, whatever else changes at the same time |
| Profiles: list, create, change, assign to clients, reset, delete; shared games | `management/profiles.rs` over the registry in `profiles.rs` (see [Profiles](PROFILES.md#management-contract)). Reset and delete hold the authorization gate and refuse a profile that a session runs in |
| Copy a profile, stop that | The same file: begun like a reset, then run by `follow_copies` without the gate. [How it gives way](PROFILES.md#copy) |
| Name a client | Optional, display-only metadata in `state.toml`, written through the state transaction |
| Configuration | `config_store` (below) |
| Run health check | `healthcheck::recheck_in_server` (below), serialized |
| Backup, check, restore | `management/backup.rs` (web only). A restore names the configuration revision that was checked, keeps a copy beside the state file, saves the configuration through `config_store` first, then the records of profiles, the settings of clients paired here and the hidden applications. A backup holds no trust and grants none |
| Library, rescan, show/hide, box art | `app_scanner::Library` (see [Application catalog](APPLICATION_CATALOG.md)); box art is the cached `/appasset` rendering |
| Restart | Triggers the global shutdown with `ShutdownReason::Restart` after answering; once shutdown completes, `src/restart.rs` marks every descriptor close-on-exec and executes the executable path recorded at startup (an upgrade takes effect) with the original arguments, keeping the PID, so it works without a supervisor |
| Show tray | Wakes the server's tray launcher (`src/tray/launcher.rs`), which starts a tray hidden from its menu again; `pyroshine open` asks when no tray answers |
| History, updates | `management/history.rs`, `management/updates.rs` (below; web only) |
| TrueHDR runtime: download, cancel, remove | `management/true_hdr.rs` over `true_hdr_runtime.rs` (below; web only). A download needs `accept_terms` |
| Web setup code | `management/auth.rs` (D-Bus only: proves control of the streaming account) |

Transports authenticate the caller and map results; they never re-implement a
rule. Documents are sanitized views: no session keys, PINs, pairing secrets or
private keys cross either transport.

`GetClients`, `GET /api/v1/clients` and client change events include the
saved `settings.stream_profile` and optional `authorized_profile`. The profile keeps an optional
device type and a family (`auto`, `mac_enhanced`, `qt_v_plus`, `moonlight_apple`,
`void_link` or `nightjar`) and a compatibility mode (`auto`,
`standard` or `foundation`). A profile save serializes with the native
launch/resume admission gate. The authorized snapshot belongs to that
generation and is cleared by teardown. See
[Game Mode client diagnostics](CLIENT_INTEGRATION.md#game-mode-client-diagnostics).

## Event hub

The `follow_*` tasks (session, pairing, statistics, problems,
library, profiles) and the history writer publish each change once to `management/hub.rs`,
a bounded `broadcast`. The D-Bus service turns the few that the tray and `pyroshine pair` follow into
signals; each web event stream turns all of them into Server-Sent Events. A transport that lags loses
events and resynchronizes from complete snapshots; no publisher waits for a
consumer. The hub counts open web event streams: statistics and library
progress are serialized only while a page watches them (the tray shows neither).

## Web transport

`management/web/` serves the frontend's files and
`/api/v1/` on a listener of its own (`[management]`, default
`127.0.0.1:47990`), never on the GameStream ports, with bounded connections
(`Ingress`), header and body deadlines and body limits. Files under
`share/pyroshine/web` are read once at startup into a map; request paths are
only keys into it. Text files are held and sent as gzip: the build stores them
as `name.gz`, a plain file is compressed when it is read, and a browser that
does not accept gzip gets the file unpacked. A browser that already has a file
(`If-None-Match`) gets `304`. Every request passes, in order: the `Host` allow-list (IP
literals, `localhost`, the host's names on non-loopback listeners and
`allowed_hosts`, defeating DNS rebinding); same-origin checks (`Origin` equal to
`scheme://Host`, `Sec-Fetch-Site`); for changes a JSON content type; then the
session (`auth.rs`) and, for changes, the session's CSRF token. Responses carry
a strict CSP and are never CORS-enabled. A non-loopback address requires HTTPS
(browser-facing rustls config without client-certificate requests).
`GET /api/v1/stream` starts with a complete overview after subscribing to the
hub, then forwards events with increasing IDs; it re-checks its session on
revocation and every 20 s heartbeat and closes with an `auth` event when the
session ends.

## Administrator authentication

`auth.rs` stores one PBKDF2-HMAC-SHA256
password verifier and SHA-256 hashes of session tokens in `management.json`
beside `state.toml` (0600, durable replace). The first password needs a
one-time setup code, issued only over the same-user D-Bus interface
(`CreateWebSetupCode`, `pyroshine web setup`), so neither a loopback
browser nor a paired client can claim the server. Sign-in always issues a new
token (no fixation); sessions expire idle (7 days) and absolutely (30 days);
the CSRF token is derived from the session token. Failed attempts lock the peer
address out progressively within a global budget, and PBKDF2 runs on blocking
threads, at most two at a time. A damaged credentials file fails closed until
a reset code replaces it. Sensitive actions are logged under `pyroshine::audit`.

## D-Bus transport

`dbus.rs` exports `io.github.karsyboy.Pyroshine` (interface
`…Pyroshine.Management1`) on a private, same-UID bus started by
`local_bus.rs`, at `management-bus` in the daemon's private runtime directory.
It is independent of the desktop and is supervised and reaped by the daemon.
A bridge exports the same operations on the desktop session bus when available;
`MOONSHINE_MANAGEMENT_BUS` instead selects an explicit test-instance transport
without claiming the desktop name. Every method checks the caller's Unix user. zbus serves methods on its
own executor; work that needs Tokio is handed to the server runtime. The
interface is optional: without a bus name the server and its web interface run
unchanged. The `pyroshine pair`, `web` and `diag` commands discover the private
socket, with `MOONSHINE_MANAGEMENT_BUS` taking precedence and the desktop bus
as a legacy fallback when no private socket is found. The server gives its tray
the address in the same variable. `pyroshine pair` pins the
current unique bus owner and matches completion by client ID and request
token; PIN submission alone never reports success. The tray's bus name (`io.github.karsyboy.PyroshineUi`) marks it
present, which hands pairing notifications to it.

The interface has only what something calls. Add a method or signal together with
its caller; everything else belongs to the web interface.

| Methods and signals | Used by |
| --- | --- |
| `GetServer`, `GetPairing`, `ApprovePairing`; `PairingResolved` | `pyroshine pair` |
| `GetWebUrl`, `CreateWebSetupCode` | `pyroshine web` |
| `GetSupportBundle` | `pyroshine diag` |
| `ShowTray`, `GetWebUrl` | `pyroshine open` |
| `GetSession`, `GetPairing`, `GetWebUrl`, `EndSession`; `SessionChanged`, `PairingChanged`, `ServerEvent` | The tray |
| `GetClients`, `RevokeClient` | An administrator [without a browser](SECURITY_ADMINISTRATION.md#revoke-a-client) |

`API_VERSION`, in `GetServer`, is raised when something is removed or changed, not
when something is added. An update replaces the commands at once, but the server
only when it is restarted, so the two can differ. `pyroshine pair` then
stops before it asks for anything and says which one is older. `web`, `diag`,
`open` and the tray do not compare versions: what they use is in both.

PIN approval can carry the operator's device type and family on the pending
request. A QR invitation carries the selected device type and assigns the
Nightjar family when redeemed. The state file records these choices in the
transaction that pairs the certificate.

The `POST /api/v1/clients/settings` document includes optional
`settings.stream_profile` for compatibility, display luminance and Auto HDR.
The `settings.profile` field identifies the game profile used last. Omitting
`stream_profile` preserves it. Send its default values to clear it. Device
backups include both settings.

Earlier Game Mode development builds stored the stream profile under
`client_metadata.<fingerprint>.profile` or as a `profile` object in stream
settings. The server reads these values and writes them as `stream_profile`
on the next settings change. An old stream profile object alone grants no
access to the Main profile.

## Session status

`SessionManager` publishes a `ManagerStatus` snapshot when
its mutex is released after a change (the guard publishes, so no transition can
forget), and the control stream publishes `ClientPresence` when the peer that
authenticated the current generation attaches or leaves. `session/status.rs`
derives the public phase:

| Phase | Derived from |
| --- | --- |
| `idle` / `stopping` / `error` | `Idle`; `Stopping` or a triggered stop; teardown past its deadline |
| `starting` | Initialize/launch/start transition, or the first generation's client not yet attached |
| `streaming` | Streams committed and the current generation's authenticated control peer attached |
| `client_disconnected` | That peer left (disconnect or ping timeout) and nobody resumed, or a waiting client exceeded `[stream].timeout` |
| `reconnecting` | `/resume` rotated the generation, or a reconnect ANNOUNCE/PLAY is pending or in progress |

A retained session without its client is therefore never reported as
streaming, and a peer of a replaced generation cannot make it so.

## Client address

Session details report the client IP from the manager's
current `StreamAuthorization`, falling back to the launch context only during
initialization before the first grant exists. An accepted HTTPS resume rotates
that authorization and publishes its new generation through `ManagerStatus`,
so management publishes a session event with the new address to both
transports. The launch address stays in `SessionContext`; the session
epoch, start time and application lifetime survive client changes. A rejected
resume does not rotate authorization. An accepted resume owns the reported
address even if the client has not completed ANNOUNCE/PLAY.

## Foreground application

Each session record owns a watch receiver for its
compositor's primary application metadata. The compositor publishes only
changed values on primary-focus selection and title/class/app-ID events.
Management subscribes before reading session details and also waits on that
receiver, so focus-only changes produce `SessionChanged` without a lifecycle
transition; the event reaches the web interface and the tray.
`SessionDetails.application` remains the configured Moonlight entry and ID;
the additive, optional `foreground_application` contains only a display title.
The channel belongs to the session lifetime, surviving disconnect/resume and
being replaced on a new session. Neither reporting nor signal delivery runs in
the frame path or waits for a UI consumer.

## Configuration store

Pyroshine never rewrites `config.toml` on its own, so
the file is user-authored. A save deserializes the submitted values into
`Config`, runs `Config::validate` plus schema range checks on changed settings,
and edits the user's TOML document with `toml_edit`: only settings whose typed
value changed are touched, unchanged entries of a list of tables (applications,
scanners, overrides, PC commands) keep their original tables and comments, an
emptied list is written as `[]` (an omitted one means the defaults), and a
created `[webserver]` table is written complete. A list keeps the form it has in
the file, `[[header]]` tables or an array of inline tables; a new one gets
headers unless its parent is an inline table or written with dotted keys.
The edited document must parse back into exactly the submitted configuration
or nothing is written. Saves are serialized, rejected when the file's content
revision changed since it was read, and replaced atomically with the previous
permission bits through `durable.rs`. Configuration is still read only at
startup; a save reports `restart_required` when the file differs from the
running configuration. The editor's schema (`management/schema.rs`) is tested
to cover exactly the settings `Config` serializes, and its choice values are
serialized from the Rust enums.

`management/schema/settings.rs` decides where the settings page shows each
setting: its section, the section's group in the menu, and a heading within
the section. Sections follow what a setting is for, not its TOML table.
`applies_when` names the settings that decide whether a setting has an effect;
the page hides it otherwise, so a condition must cover every use, including
overrides of single applications. A merged section's old ID stays in
`web/src/config/sections.ts`, so links to it keep working.

## Telemetry

Both encoders already publish one `FrameStats` per frame on the
benchmark's `broadcast` channel. The management service subscribes while a
client is streaming, drains the channel on a 250 ms timer (no per-frame
wakeups) and summarizes one-second windows. It keeps the last 120 windows for
support bundles, feeds each to the session history and publishes it while a
web page observes (see the event hub). `broadcast::send` never blocks: a receiver that falls behind
loses the oldest samples, which are counted, and with no receiver (no
streaming client) it remains a no-op. Each sample also carries the frame's
capture pacing, content age and content-time interval since the previous new
frame (the frame time the client sees in RTP), summarized as the window's
frame pacing, and its `CaptureOrigin`: direct export, direct export with late
layers, or composition and the first `DirectReject` that required it (a fixed
enum, never a per-frame string), summarized as the window's capture path.
The FEC percentage each frame's layout carried is summarized as the window's
`fec`, together with the client's FEC status reports. Events outside the frame
statistics are counted where they happen in one `stream::counters::StreamCounters`
(relaxed atomics, one set for the server's lifetime, shared through the session
manager): FEC reports (with the worst share of a block lost), keyframe and
reference-invalidation requests and the control channel's round-trip time at
each client ping on the control stream, socket-buffer waits per frame and host
queue drops in the video sender, and audio underruns in the Pulse server. Each
window reports the difference since the previous reading in `fec` and
`network`; the maxima reset on each reading, which only the aggregator takes.
Nothing is counted per packet, and the socket wait clock is read only when the
send buffer is full.

## GPU readings

Once per window, `gpu_sensors::GpuSampler` reads the capture
GPU on a blocking thread (`StreamStats.gpu`): `hwmon` temperature, power and
clocks for every driver, amdgpu's `gpu_busy_percent`, `vcn_busy_percent` and
VRAM counters, Intel's actual frequency, and NVML (loaded at runtime from the
NVIDIA driver) for NVIDIA. GPU time is attributed from DRM fdinfo
(`drm-engine-*`, or xe's `drm-cycles-*`, per client ID, deduplicated across
descriptors) to two process groups: the application's sandbox (its init and
every process below it, also in Steam's nested sandboxes) and Pyroshine's own
service cgroup without them, which includes XWayland. The proprietary NVIDIA driver publishes no fdinfo counters:
there, a group is present when NVML's running-process lists name one of its
processes (with its memory), and its busy shares average NVML's per-process
utilization samples in the window, which exist only for processes busy in a
recent sampling period. NVML is loaded and initialized once per process and
never shut down. Missing sensors are omitted, never reported as zero. Opening
the GPU and each reading have a 3 s deadline; a step that
misses it is abandoned for the stream with a warning, and statistics continue
without it. Each stream logs `Collecting stream statistics` with the backend.

## Findings

Each published window is read by `management/findings.rs`
(`StreamStats.findings`): an encoder slower than the frame budget while frames
are missed, a game rendering below the stream rate while every frame is
delivered, skipped captures, socket failures or discarded packets, high
pipeline latency, mostly composited frames, or uneven frame times under fixed
pacing. GPU readings refine them: an encoder that misses frames names a
saturated encode engine or a GPU kept busy by the game, and a fully busy GPU
that costs frames (`gpu_saturated`) states the application's and Pyroshine's
graphics and compute shares. Each finding has a stable ID, the window's numbers and a hint. Rules
name a cause only when the numbers show it, and they see only the host: client
decoding and display pacing are outside them. Analysis runs on the management
task once per window, never on a media path.

## Failure causes and events

The launch path returns a typed
`session::failure::SessionFailure` (stable code, message, optional hint)
instead of a bare error: an empty or missing command, an invalid hook, working
directory or profile, a failed pre command or sandbox, an exit during launch
with its exit status or signal,
stream sockets, compositor start and manager state. A failed socket names its
stream and port; `session/system.rs` logs the typed cause (`StreamSetupError`)
once. `/launch` answers with it as
`status_message`, which Moonlight shows in its error dialog. A failure that
ends a created session is also recorded as that session's `StopCause` in its
`StopCauseSlot`; so are the application's exit (the exit status or signal of
the sandbox's init, which `sandbox::launcher` reports as an `ExitOutcome`) and
a terminal encoder error. The first cause recorded before the stop wins; teardown copies it into
`StopRecord`, and `LastStop` reports it as `detail` and `hint`. RTSP
negotiation rejections, which stock clients show only as a status code, and
launch failures are reported through `SessionManager::report_problem`.
Management keeps the last 50 problems and unexpected stops, and with the level
`info` the profiles that were [emptied after a use](PROFILES.md#emptied-after-each-use), as `ServerEvent`s
(`GET events/recent`), publishes each as an event on both transports, and includes them in
the diagnostic report (`GET diagnostics/report`) with the server, health, session, latest statistics and
host facts (kernel, OS, CPU, memory, GPUs, service unit).

## Support bundles

`GetSupportBundle` returns a gzip-compressed tar archive
built by `crate::support` on a blocking thread: the diagnostic report, the
statistics history, host facts, one GPU sensor reading, the configuration,
`systemctl status` and the last 3000 journal lines of the service unit (found
from the daemon's own cgroup), and `vulkaninfo --summary`; external commands
have a deadline. `pyroshine diag` saves it, and collects a bundle itself when
no daemon is reachable, running the health check only when no Pyroshine server
runs. Everything passes through one `Redactor`: the home directory, user and
host names, the configured server name, the server ID, client IDs and names,
profile IDs and names from `state.toml`, fingerprints, UUIDs and IP addresses become placeholders,
and the configuration is redacted by setting (unknown keys are blanked; the
schema test guarantees every real setting is known). The diagnostic report is
redacted the same way.

## Health checks

The server information (`GET server`) carries the startup report; each check has a
stable ID, the first line of its message, and the remaining lines (the remedy
the command line prints indented) as its hint. `POST health/run` runs
`recheck_in_server`, which differs from the standalone check in two ways: it
never binds the server's own TCP listeners (and the UDP stream ports only while
idle), and while a session exists it repeats the previous GPU probe results
instead of creating encoders next to the live stream. Capabilities advertised
to clients stay those probed at startup; a recheck whose verified profiles
differ adds a warning that a restart applies them.

## Support bundles over the web

`POST /api/v1/diagnostics/bundle` returns the
same archive as an attachment; it needs the CSRF token like a change because it
is expensive and holds logs.

## Session history

`history.rs` keeps a `Recorder` that follows the session
snapshots and statistics windows in memory and produces a row write when a
session opens, its client disconnects or resumes, every 120 windows of
streaming, and when it ends (with the stop record and a summary of the
windows: frame rate, bitrates, FEC and client loss, drops, per-stage averages
and worst p95, GPU load and temperature, finding counts). Each window also
extends the session's timeline (`timeline.rs`): at most 360 points; when it
fills, neighbouring points merge in pairs (never across a gap in streaming)
and later points cover twice as many windows, keeping sums, extremes and
weighted averages. The timeline is stored in its own `timeline` column, added
in place without changing `user_version` so an older Pyroshine still opens the
database; pages never read it, and a write without one keeps the stored
timeline.
Writes go to one writer thread owning SQLite (`history.sqlite3`, bundled
`rusqlite`) over a bounded channel with `try_send`: a slow disk drops a write
and counts it; nothing on a management task, let alone a media path, waits for
storage. The writer applies age and count retention after each write, migrates
by `user_version` (records are versioned JSON, so fields can be added), moves a
database that fails `quick_check` aside and starts a new one, closes rows left
open by a previous run as `interrupted`, and reports storage failures to the
page. An entry names the [profile](PROFILES.md) its session ran in. Only host
measurements are stored; client addresses and labels only when
`record_client_address` is on.

### Play times

`history/play.rs` records how long a [profile](PROFILES.md) was played. An entry alone cannot
tell: its start and end include the time without a client, its streaming time includes
pauses, and its last foreground window may be Steam's own. So the statistics windows
of a session in a profile, except those while the application is paused, are also added up by hour and
by game. The game is the launched one while Steam says that it runs, otherwise the one whose Steam app
ID the foreground window has. IDs tell games apart, since a window can change its title.

This is kept in a `play` column, which, with its index, is made with the first session in a
profile and keeps `user_version`; pages never read it. The index covers the query, so that adding up does not read
records and timelines. The writer thread does it, for at most the 20,000 newest sessions.
A session has at most 32 games, 100 characters per title and 2,000 hours and games, because
a program in the profile chooses its windows. The recorder adds the session that runs.

## Release notifications

`updates.rs` fetches GitHub's release list over
HTTPS (hyper client, rustls with the system trust store, 20 s and 2 MiB bounds)
only when the operator asks or enabled daily checks (preferences in
`updates.json`, not configuration). Versions are compared by semver precedence
on the stable or prerelease channel; the release link is built from the
validated version, never taken from the response. Update steps follow the
detected installation (`Installation::detect`: package databases, executable
location, distribution) and whether the release is a prerelease; an installation
that cannot be told gets general steps without a package manager's command.
No update is downloaded or installed.

The status is part of the overview that every connection of the web interface
starts with, so a result from while no page was open still shows. The `update`
event follows each check, change of the settings and dismissal. The tray does not
show updates.

## TrueHDR runtime

`true_hdr.rs` runs the optional download of NVIDIA's TrueHDR runtime, one at a time, with the
same HTTPS client as the release check (`https.rs`). What is downloaded and how it is checked
belongs to `true_hdr_runtime.rs`: see
[NVIDIA TrueHDR](NATIVE_PRESENTATION.md#the-downloaded-runtime). `POST true-hdr/download`
answers 422 without `accept_terms: true`, and 409 on a PC that cannot use it, while
`MOONSHINE_TRUEHDR_LIBRARY` is set, or when it is installed, loaded or being downloaded.
`POST true-hdr/remove` answers 409 while the server has the libraries loaded.

Writing, hashing and unpacking run on blocking threads, not on the workers that carry the
control stream. The status (`TrueHdrStatus`) is in the overview and the diagnostic report. The
`true-hdr` event follows each change, and twice a second the progress of a download. Starting
to use the runtime publishes nothing, so the card reads the status again when it opens.

## Notifications

While the tray owns `io.github.karsyboy.PyroshineUi` it
follows pairing snapshots and notifies the operator; when no tray runs, the
daemon uses `org.freedesktop.Notifications` directly on the desktop bus if
that service is available (coalesced to one per 30 s). No desktop bus or
notification server is required for pairing. The bus releases the tray's name when it exits or crashes. Neither
notification carries a link that approves anything.

## Web frontend

`web/` is React/Material UI built by Vite into static files
at release time (Node.js only then). A typed `Backend` contract
(`src/api/backend.ts`) is implemented over HTTP (`http.ts`: JSON requests with
the session cookie and CSRF token, the event stream). State
follows the event stream: every (re)connection starts with an overview that
replaces whatever was missed, so a lost connection, a server restart or a
reload never leaves stale state. Pages are hash routes (`#/clients?request=…`)
the tray and notifications can open. The build writes `pyroshine-web.json`
with its version; the server logs a mismatch and the page asks to reload.

## Desktop tray

The server starts the tray (`src/tray/launcher.rs`) while
the user's desktop session runs, as a child process of its own executable
(`/proc/self/exe tray --attached`, so an upgrade never mixes versions). A
service starts before any login, so the session is read from the user's
systemd manager environment (the desktop exports `WAYLAND_DISPLAY`/`DISPLAY`
there), with the process environment as fallback; it counts while its display
socket answers and the session bus has a tray host or a notification server.
The launcher checks every 10 s: a logout or new login stops or replaces the
tray, a crash restarts it after 5 s doubling to 5 min, and a clean exit
(**Hide Tray Icon**) keeps it hidden until the next session or server start.
The child exits when its standard-input pipe from the server closes; the
service cgroup also ends it. Headless hosts never start it, and
`[management] tray = false` disables it.

The tray waits for the private management name and uses that bus for state,
commands and pairing events. Its own bus name, StatusNotifierItem, notifications
and browser activation remain on the desktop bus. Loss of either transport
ends an attached tray so the launcher can reconnect it.
The tray shows the server's state as a StatusNotifierItem (`ksni` on
async-io, matching the server's zbus executor) and owns no streaming
resources. Process isolation keeps a tray fault away from streaming. It follows the server's bus
name with the supervision of `attach.rs`: while the same owner stays, a failed
subscription or snapshot is retried with backoff from 0.5 s doubling to 30 s;
an incompatible or denied daemon is reported and waits for a new owner; a new
owner abandons the pending attempt, and each attempt publishes only while its
generation is current. Clicks open web pages through the portal's `OpenURI`
with the click's XDG activation token (`xdg-open` as an argv fallback); the
address comes from `GetWebUrl` and is limited to known routes, so no credential
is ever in it. End Session calls the server directly. One tray runs per session
(its bus name); it exits without an answering Wayland/X11 socket and when the
session bus closes. `pyroshine open [page]` (the application-menu entry) asks
the running tray to open a page, or opens it directly.

## Desktop Mode operations

The web interface has `GET /api/v1/desktop`, `POST /api/v1/desktop/authorize` and
`POST /api/v1/desktop/restore`. The usual administrator session and CSRF
protections apply. The status call probes native support; it does not take
over displays. See [Desktop Mode](DESKTOP_MODE.md).

## Validation

- `management/web/tests.rs` runs the HTTP API over a real listener:
  authentication, CSRF, `Host` and origin checks, and limits. Never weaken one
  of these protections to make a client work.
- The D-Bus interface tests start a private bus and need `dbus-daemon`.
- `management/schema.rs` tests that the editor schema covers exactly the
  settings `Config` serializes. Regenerate the frontend's copy with
  `MOONSHINE_UPDATE_UI_FIXTURES=1 cargo test -p moonshine-core ui_schema_fixture_is_current`.
- The frontend has its own checks (`npm run typecheck`, `npm test`,
  `npm run build` in `web/`).
- The [web interface acceptance checks](../web/README.md#acceptance-checks)
  need a GPU host, browsers, a desktop session for the tray and a Moonlight
  client; record which ones you used.
