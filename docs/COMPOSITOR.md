# Scene capture, cursor lifetime, and Steam input

Pyroshine captures the visible compositor scene independently of the selected
keyboard, pointer, and Steam controller input targets. Virtual controller
emulation selects the device family; Steam Input routing and compositor focus
determine how applications receive that input.

## Ownership and frame handoff

The embedded Smithay compositor is the isolated capture backend (see
[Capture backends](CAPTURE_BACKENDS.md)). It owns the visible scene and input
focus, not codec negotiation or packet transport. The shared frame contract
(`session/capture/frame.rs`) carries the exported DMA-BUF, color/HDR metadata
and consumption signal to the video pipeline. Capture demand
is separately generation-tagged; see [capture admission](PIPELINE_OPTIMIZATION.md#capture-admission-and-presentation).
Service buffer releases and input even when capture is blocked or the scene is
clean. [Architecture](ARCHITECTURE.md) explains session and stream ownership.

Capture buffers are rendered by GLES and read in place by the encoders' Vulkan
device, so they are allocated only with DRM modifiers both support:
`gpu::ImportableModifiers` lists the (format, modifier) pairs the capture device
imports as a DMA-BUF for sampling, and the compositor intersects its EGL render
modifiers with that set for the SDR and HDR pools. A GPU's EGL can render to
modifiers its Vulkan driver cannot import (NVIDIA's compressed block-linear
kinds and the implicit modifier); PyroWave rejects those on every frame. Direct
export and DMA-BUF overlay layers apply the same check to client buffers and
composite anything else (`direct_reject_format`).

Composition renders into at most three output-sized capture buffers. One is
allocated when the compositor starts or the output mode changes, proving the
mode is importable; composition allocates the others only when every allocated
buffer is still being read, always renders into the lowest free one, and frees
any buffer unused for 30 seconds. A directly exported game therefore holds no
capture buffers after its first half minute (three are 96 MiB at 4K SDR and
192 MiB at FP16 HDR). Frames already exported keep their own DMA-BUF reference.
The GLES renderer caches every DMA-BUF it imported or rendered into and cleans
that cache only after rendering, so the refresh tick cleans it whenever a client
destroys a `wl_buffer` or a capture buffer is freed; without that, a game's old
swapchain stayed in VRAM for a whole directly exported session.

Clients choose their buffer formats from the `wp_linux_dmabuf_v1` feedback.
It lists every format EGL can sample, with the pairs in `ImportableModifiers`
first, in a preference tranche flagged `scanout`. Without that preference,
NVIDIA's allocators choose the compressed block-linear modifier
(`0x0300000000e08014`), so Vulkan and Xwayland clients were composited on every
frame while only native Wayland GL was exported directly. The `scanout` flag is
what reaches X11 games: Xwayland reports only scanout tranches to DRI3 clients
as the window's modifiers, and a sampling-only preference changes only native
Wayland clients. Direct export is this compositor's scanout, since the encoder
reads the buffer unchanged.

The initial pool and resolution/HDR reconfiguration also check the actual
exported buffers, since GBM can substitute an unrequested modifier. An
unsupported allocation fails setup before any frames use it.

The implementation is under `moonshine-core/src/session/`:

| Concern | Code |
| --- | --- |
| Event loop, GPU and renderer setup | `compositor/{mod,event_loop,graphics}.rs` |
| Compositor state, grouped by owner, and the steps of a capture | `compositor/state.rs`, `compositor/state/`: scene, direct export, late layers, composition and export, pacing, output scaling |
| Wayland and X11 protocol handlers, applying focus | `compositor/handlers.rs`, `compositor/handlers/` |
| Capture eligibility | `compositor/capture.rs` |
| Admission and the frame contract shared by every backend | `capture/{admission,frame}.rs` |
| Cursor | `compositor/cursor.rs`; for a client that draws it, `compositor/client_cursor.rs` |
| Focus selection, the selected windows and Steam classification | `compositor/{focus,focus_windows,x11_focus}.rs`, `compositor/x11_focus/` |
| Input injection | `compositor/input.rs` |
| Native color protocols and draws | `compositor/{color_management,color_render}.rs`, `compositor/color_management/` |
| Controller emulation | `stream/control/input/` |

## Configuration

Both settings are optional and default to automatic behavior (see the [configuration reference](CONFIGURATION.md)):

```toml
[compositor]
capture_mode = "auto" # auto | composited

[stream.control.gamepad]
# auto | xbox | xbox_elite | dualshock4 | dualsense | dualsense_edge | switch_pro
# | steam_controller_classic | steam_controller | steam_deck
emulation = "auto"
```

`auto` capture directly exports a fullscreen DMA-BUF only when it represents the
whole visible output. `composited` uses the existing GLES output DMA-BUF pool for
compatibility diagnosis. There is no forced direct mode.

Automatic gamepad emulation preserves Xbox/Elite, PlayStation/PS5, Nintendo/Switch,
and explicitly identified classic Steam Controller/Steam Deck models. A Valve
controller without model metadata becomes the 2026 Steam Controller. Unknown and
future kinds use the `motion_profile` pad (DualSense by default) when they report
motion sensors, else an Xbox Wireless Controller. A forced setting chooses the
virtual model itself; `xbox` is the Xbox Wireless Controller.
See [native controllers](NATIVE_CONTROLLERS.md).
The existing motion, touch, battery, feedback, hotplug, and active-mask paths
remain in place; advanced features depend on the virtual family selected.

## Cursor source of truth

There is no inactivity timer. An active visible cursor remains visible until
client cursor state changes. Mouse/pen use can activate the initial fallback;
controller events do not activate it and cannot change application cursor intent.
Pointer activity cannot undo an explicit `Hidden` request.

### Game-driven cursor warps and transient hides

Games with native controller support move the cursor themselves with
`SetCursorPos`, which Wine turns into `XWarpPointer`. Rootless XWayland reports a
warp to the compositor (as a pointer-lock position hint) only while the X cursor
is hidden, so Proton brackets each warp with `XFixesHideCursor` and
`XFixesShowCursor`. XWayland forwards the hide immediately but delays the re-show
until the next motion or 5 ms, so the compositor receives a hide/show pair for
every warp; an unmodified cursor would be missing from the frames captured in
between. Gamescope never shows these hides, because it reads the cursor image
through XFixes.

`CursorState` therefore keeps presenting the previous image for one output
refresh interval after a hide request. A hide that is reverted within that
interval is never presented; a hide that lasts longer is presented at the next
refresh, so an application hide still takes effect within one frame. The
request itself is recorded immediately: pointer use still cannot undo it.

The pinned Smithay revision is
[`0ff00983b6007257a7a161a4fe8b14a778e2ac8f`](https://github.com/Smithay/smithay/tree/0ff00983b6007257a7a161a4fe8b14a778e2ac8f).
Its [`wl_pointer.set_cursor` handler](https://github.com/Smithay/smithay/blob/0ff00983b6007257a7a161a4fe8b14a778e2ac8f/src/wayland/seat/pointer.rs#L421)
reports a custom `Surface` or `Hidden` for an accepted client request. Its
[pointer replacement](https://github.com/Smithay/smithay/blob/0ff00983b6007257a7a161a4fe8b14a778e2ac8f/src/input/pointer/mod.rs#L141)
and [leave handling](https://github.com/Smithay/smithay/blob/0ff00983b6007257a7a161a4fe8b14a778e2ac8f/src/input/pointer/mod.rs#L823)
also report `default_named()` as a framework fallback. Pyroshine does not
advertise `wp_cursor_shape_manager_v1`; a default named callback is therefore
not sufficient evidence to activate an untouched startup cursor. Other images
activate cursor state, while fallback resets retain existing activation.

A destroyed custom cursor falls back to the default image only for an already
active cursor. Destroying an older, replaced surface cannot replace the current
image. Image/hotspot requests, cursor commits, movement, and destruction mark the
scene dirty. Existing output damage tracking and static-screen keepalives remain.
If cursor-shape protocol support is added later, explicit named requests must be
distinguished from Smithay's fallback callbacks.

## Scene and input decisions

`direct_scanout_source()` consumes classified special-window state and cursor
visibility, then checks the actual top visible source. Cursor, Steam overlays,
notifications, external overlays, dropdowns, decorations, scaling, popup trees,
and independently visible subsurfaces require composition. An opaque fullscreen
source can cover mapped background windows without making them independently
visible.

When a native toplevel has a shell buffer larger than the output
and a topmost opaque subsurface fills its configured window at the output
origin, scene scaling and pointer mapping use the subsurface's logical size.
The subsurface covers the output even if the shell declares an opaque region.
During a mode change the compositor keeps fitting the previous fullscreen
subsurface until the application updates its geometry and picture. A viewport
on the swapchain can make its logical size differ from the buffer dimensions.

The exported surface is the topmost buffered surface of the top window's tree,
which need not be the shell surface. Wine's Wayland driver gives each toplevel a
transparent ARGB placeholder buffer, without an opaque region, and presents the
game's swapchain, with its color description, on a desynchronized subsurface
above it. A topmost subsurface whose location, view and buffer fill the output 1:1
and that is opaque hides everything below, so its buffer is exported, and its
color description and HDR metadata describe the frame. A surface is opaque when
an opaque region covers the output or its buffer format has no alpha channel;
Mesa's Vulkan WSI chooses such formats for opaque swapchains without declaring a
region. Any other content above the shell surface is reported as `subsurfaces`.
Frame callbacks and presentation feedback still cover the whole tree, and
commits on such a subsurface count as the application's commits in the cadence
diagnostics. Buffer dimensions, lifetime, crop, scale, rotation, position, and the
existing DMA-BUF checks still apply. Eligibility performs no X11 queries and
allocates no window list. Current color management passes through pixel data and
metadata; no new color conversion or SDR intermediate is introduced.

Pointer movement uses the inverse of the scene transform. Its bounds use
the same inverse transform, so an application that continues presenting a
larger buffer after a mode change can still receive input across the
visible picture. They end at the picture, not at the output: the bars beside
a letterboxed picture belong to no application.

### Cursor drawn by the client

While a client draws the cursor (`separate_cursor`), no frame shows it: moving it
or changing its image neither marks the scene dirty nor prevents direct export.
`report_cursor` runs after every event loop dispatch and publishes the whole
state (`capture::cursor::CursorView`) through a watch channel, so the control
stream always sends the newest one. What the client is told is in
[client integration](CLIENT_INTEGRATION.md#pointer-drawn-by-the-client).

The cursor's surface gets frame callbacks on every refresh tick, whoever draws
it. XWayland holds a new image back until the callback of the previous one.

`with_pointer_constraint` holds the surface's state lock. Read anything else of
that surface before it; doing so inside blocks the compositor for good.

Qt V+ uses the same capture endpoint for local cursors in SDR. The control
stream sends images and visibility, and Qt places the pointer. SDR and HDR
scenes within a negotiated HDR stream use the composited pointer throughout.
See [Qt V+ cursor negotiation](CLIENT_INTEGRATION.md#moonlight-qt-v-local-cursor-in-game-mode).

### Late composition (cursor and Steam notifications)

Two scene elements can be composited after capture instead of rendering the
whole frame through GLES: a Steam notification and, above it, the cursor. The
active consumer declares which layer kinds it draws
(`CaptureReceiver::set_overlay_caps`: CPU texels and/or client DMA-BUFs; the
conventional codecs' converter and PyroWave's 1:1 scaler since fork C API 0.9
draw both). When the scene *without* those elements is directly exportable, the
compositor exports the game's DMA-BUF with `ExportedFrame::overlays`, bottom to
top, and the encoder blends each layer the way GLES would: texels premultiplied,
scaled by the element alpha (the window's `_NET_WM_WINDOW_OPACITY` for a
notification, one for the cursor), source-over in the frame's own encoding,
before color conversion. The direct-export source lookup skips a notification
it composites as a layer.

* Cursor: drawn at the GLES position (named cursors at the pointer, client
  cursors at pointer minus hotspot plus surface offset); the default xcursor or
  a client `wl_shm` ARGB/XRGB8888 surface. Texels are copied only when the image
  changes (surface + commit counter).
* Notification: drawn at the window's position; an 8-bit
  ARGB/ABGR/XRGB/XBGR DMA-BUF (XWayland normally delivers these) whose planes
  share one buffer is read in place and held with the game buffer until the encoder's reads finished; a
  `wl_shm` buffer is copied like a cursor. X formats ignore the alpha byte.

Each overlay must be sRGB. The exported surface must be sRGB too, or, in an
HDR stream, BT.2020/PQ when the consumer declares `OverlayCaps::PQ_SOURCE`.
For Wine, the swapchain child can declare HDR even when the window root has no
color declaration, so the compositor checks the surface it will export. Over a
PQ source the H.264, HEVC and AV1 converter encodes each layer into PQ before
the blend, as `color.frag` draws an sRGB element into a PQ frame:
unpremultiplied, converted at the 203 cd/m² SDR reference white, premultiplied
again, then blended in PQ. PyroWave's scaler does not declare `PQ_SOURCE`, so
an HDR scene with overlays is composed with color management there, as is any
other source encoding. A clean HDR scene remains directly exportable.

For [Auto HDR](NATIVE_PRESENTATION.md#auto-hdr-eligibility), the conventional
converter, or PyroWave's Auto HDR pass, expands the SDR game base first and
blends compatible layers at the configured white
(`OverlayCaps::EXPANDED_SOURCE`). These layers can accompany a direct DMA-BUF
or a GLES capture of the base. The base and notification DMA-BUF remain held through
the same conversion completion.

Every layer must be 1:1: one surface without subsurface content, buffer scale
1, normal transform, no viewport crop or scale. A Steam notification must
also fit without its own scaling transform. Anything else (scaled output,
fractional scale, interactive Steam overlays, dropdowns, decorations, cursor
DMA-BUFs, multi-plane formats)
keeps GLES composition; counters report `direct_reject_cursor` or
`direct_reject_notification`. A frame whose layers a consumer can no longer draw
(a racing epoch switch) is dropped, never encoded without them. PyroWave blends
layers in its scaler's unscaled input fetch; that specialization may round
differently from the plain scaler at the level of relaxed-precision arithmetic
(62-71 dB PSNR in the fork's overlay test), while full-opacity binary-alpha
layers decode identically to pre-composited input under the same variant.
`late_cursor_frames`/`late_notification_frames` in `Video capture resources`
and `late_layer_frames` in `Video conversion summary` count them.

### Buffer readiness

A surface commit whose new DMA-BUF still has pending GPU writes is applied
only when those implicit fences signal (a Smithay pre-commit blocker), so the
compositor latches the newest completed frame and delivers that commit's frame
callbacks afterwards. Latching earlier would hand captures buffers still
queued behind a GPU-bound game, making every consumer (GLES composition or
encoder import) wait on them.

### Steam classification and input

Steam classification has one rule: `STEAM_OVERLAY != 0` is interactive when it
spans the virtual output width or requests `STEAM_INPUT_FOCUS`; otherwise it is a
passive notification. Property and geometry events update this classification.
There is no second fixed-pixel-width detector. Classified layers paint above the
game, its decorations, and dropdowns with their cached window opacity.

Every window is drawn where it is in the scene: an X11 window where the X
server places it (a window's own `ConfigureRequest` position is granted, as a
desktop window manager would), a native toplevel where it is mapped. Pointer
hit testing uses the same places, so what is drawn is what is clicked.

The output behaves like a monitor of the stream's resolution. With Steam's
default `AUTO` scaler, a focus window that fits the output is drawn 1:1, and
whatever it leaves uncovered is black: Steam's own UI (Big Picture, app 769,
below its overlays) is neither drawn nor hit by the pointer while a game window
has focus, as gamescope paints only the focus window and the layers above it.
Wine centers a windowed game set below the screen's resolution itself; Proton
letterboxes a fullscreen game set to a mode below the screen's inside its
output-sized window. A focus window larger than the output is scaled down to
fit and centered. A smaller one is never scaled up: that also scaled every
small window the game focused (a 74x36 popup zoomed the scene 52 times) and the
game behind it. A scaler Steam publishes explicitly (`FIT`, `FILL`, `STRETCH`,
`INTEGER`) scales up as in gamescope.

Output scaling is per layer, as in gamescope's `paint_window` calls. The focus
window, its dropdowns, decorations and other scene windows share one transform
that fits the focus window (grown to include an open dropdown) to the output,
anchored at the focus window's place in the scene. The Steam overlay and
notification are fitted by their own size instead: they span the X screen, so
sharing a windowed game's transform would resize them with it. External
overlays are drawn unscaled. Absolute and relative pointer input, and the
cursor, use the transform of the pointer focus window, so they follow the
overlay while it takes input.

A focused fullscreen game (and Steam Big Picture) is held at the output size, so
a game below the stream's resolution re-renders at it or is fitted up. A game
whose window asks for a size wider or taller than the stream by more than a
window frame (64 pixels; when it maps or in a `ConfigureRequest`) keeps that
size instead: it would otherwise go on drawing
at its own resolution into the smaller window, and only the top-left part of
each frame would reach the stream. While it is the focus window, the output
scale drops below the configured `output_scale` until the logical output, and so
XWayland's screen, covers the game; the game is centered in it, and the whole
scene is rendered down into the unchanged stream resolution. A larger window
alone is not enough, because Xwayland clamps the pointer to its screen. This
mirrors gamescope's separate nested and output resolutions. A request back at or
below the stream size, or focus moving to another window, restores the
configured scale, and capture reports the game as `scaling` meanwhile. A client
resuming at a resolution that covers the game drops the recorded size, so the
game follows the output again from then on. A maximized Wine window overhangs
the screen by its frame on every side, as on Windows; that overhang is held at
the output size and stays exportable, and a request that fills a screen already
grown for the game (Wine maximizing it again) keeps the recorded size, so the
screen never grows in steps after Wine.

Steam's own windows never keep a larger size. Steam creates Big Picture at
1280x800 on every screen and lays it out again at the size it is given, so that
size is a default rather than a resolution; fitting the output around it left
bars beside Steam on streams smaller than it on one axis, such as half of a
1080p screen (960x1080 or 1920x540) or 720p.

Passive notifications are excluded from primary focus, dropdown selection, and
pointer hit testing. Mapping, updating, or unmapping one changes the video scene
but does not reapply unchanged input targets. Compositor-owned root properties
are written only when their desired values change, including focusable lists.
An interactive overlay routes pointer input before game-surface hit testing. Mode 2 keeps the
keyboard on the game; closing the overlay restores the game target and unified
focused-app contract. These match the inspected
[gamescope focus logic](https://github.com/ValveSoftware/gamescope/blob/master/src/steamcompmgr.cpp).

The Steam focus contract is published from the final targets of each focus
pass (unchanged values are not rewritten):

| Property | Value |
| --- | --- |
| `GAMESCOPE_FOCUSED_APP` | App of the pointer target: the overlay while it requests input, else the focus window |
| `GAMESCOPE_FOCUSED_APP_GFX` | App of the focus (base-layer) window |
| `GAMESCOPE_FOCUSED_WINDOW` | Focus window: its X11 ID, or a native ID for an XDG window |
| `GAMESCOPE_FOCUSABLE_APPS` / `_WINDOWS` | Focus candidates; windows as `[window, app, pid]` |
| `GAMESCOPE_FOCUS_DISPLAY` | Display of the focus window |
| `GAMESCOPE_MOUSE_FOCUS_DISPLAY` | Display of the pointer target |
| `GAMESCOPE_KEYBOARD_FOCUS_DISPLAY` | Display of the keyboard target |

A display is the XWayland name (`:N`) for an X11 target and the compositor's
Wayland socket (`wayland-N`) for a native one, so a native Wayland game below
the XWayland overlay publishes different displays (mode 2 keeps the keyboard
display on the game). A native window's ID is its map sequence with bit 31
set: stable while mapped and never a valid XID. Unlike gamescope, native
windows stay in `GAMESCOPE_FOCUSABLE_WINDOWS`, with their Wayland client PID:
Steam moves a launched game to the front of `GAMESCOPECTRL_BASELAYER_APPID`
only once one of its windows is listed there. Steam cannot read X11
properties of the native ID and logs a non-fatal `BadWindow`.

While Steam names the base layer (`GAMESCOPECTRL_BASELAYER_*` set), it alone
chooses the focus window: a Wayland `xdg-activation` request is dropped
rather than kept. Wine's Wayland driver activates its window once at startup;
honoring that request on later passes kept a native game above Steam's own UI
when Steam put itself first for its controller settings. Without Steam's
control (for example a desktop session) activation still chooses the focus.
Activation state changes are delivered to native toplevels with a configure.

A new native toplevel is proposed the output size without a Maximized state;
Wine's Wayland driver draws its own window frame for a maximized window. A
toplevel that has acknowledged every configure but commits at another size is
proposed the output size again, once for that size and output size, so a
nested wlroots compositor (whose wayland backend drops the first size) adopts
it. Wine ignores a size sent without maximized, fullscreen, tiled or resizing
state, so a windowed Wine app keeps its own size; proposing it on every commit
looped configure, acknowledge and commit.

Steam closes its overlay by making it transparent; a transparent Steam surface
holds no role. A window that is unmapped or destroyed (with or without a prior
unmap) is retired by one idempotent path: it leaves the space, its metadata and
transient links, and every overlay, notification, external-overlay, dropdown,
decoration, input-focus and pointer-focus reference, then focus is re-evaluated
so input returns to the game.

When the overlay takes keyboard focus, Wine deactivates a fullscreen game, which
may minimize itself with `WM_CHANGE_STATE` and then waits for the window manager
to update `WM_STATE` before any further state change, including its restore. The
compositor acknowledges the iconic state without unmapping the window
(gamescope's `handle_wm_change_state`), and a window becoming the focus is set
back to normal (`DetermineAndApplyFocus`). Steam's overlay moves only keyboard
focus and leaves the focus window unchanged, so an acknowledged iconic window is
also set back to normal when it regains keyboard focus; Wine then restores the
game and it recreates its swapchain.

X keyboard focus is owned by the compositor. Its chosen keyboard window is
watched for `FocusOut` on the compositor's own X11 connection (event-driven, no
polling); when a client moves focus to another toplevel or drops it to `None`,
focus and `_NET_ACTIVE_WINDOW` are restored, as gamescope does. Focus moving to a
window inside the chosen one (a Wine or Steam CEF child) is kept. Steam's CEF
windows otherwise take focus right after the overlay closes, and because
Smithay's XWM publishes every focused window as `_NET_ACTIVE_WINDOW`, Wine would
deactivate the game again.

While a Steam overlay holds the keyboard over an X11 game
(`STEAM_INPUT_FOCUS=1`), the game, not the overlay, stays published as
`_NET_ACTIVE_WINDOW`. Wine 10 and later take their foreground window from that
property, so the game is not deactivated and reactivated around every overlay
use. Gamescope's SteamOS session gets the same result by running games on their
own Xwayland server (`--xwayland-count 2`), where the overlay never changes the
active window. Games that open Steam's keyboard whenever they are activated with
a text field selected, such as Path of Exile 2, otherwise ask for the keyboard
again after every submit. The compositor restores its value whenever another
client rewrites the property, including Smithay's XWM on `FocusIn`. Below the
Steam UI itself and for native Wayland games, the keyboard window is published.

Such a subwindow is also remembered and restored (with `RevertToParent`)
whenever the compositor focuses its toplevel again, like gamescope's
`currentKeyboardFocusWindow`, instead of retargeting the toplevel. Big Picture is
a Steam-owned toplevel with Chromium's browser window embedded as a child from
another X client. Chromium counts as active, and draws `:focus` styles such as
the green Play button and the selected settings and Steam Input icons, while X
focus is inside its own window. With focus on the toplevel it is active only
while the X pointer is over its window, so any window mapped under the pointer
or a pointer grab takes the highlight away while controller navigation keeps
working.

For the same reason the input focus window is raised in the X stack as well as
in the scene. Xwayland picks the window under the pointer by X stacking order:
left below a game mapped after it, the Steam overlay would never have the X
pointer.

That Xlib connection installs a process-wide, non-fatal error handler when it
opens. Its requests target client windows that can disappear at any moment, and
X reports the resulting errors asynchronously; Xlib's default handler would exit
the server.

Steam hides overlays and notifications by clearing `STEAM_OVERLAY` and
`STEAM_INPUT_FOCUS` or by setting `_NET_WM_WINDOW_OPACITY` to zero. Smithay reports
the opacity change as its own property kind rather than as a raw atom; both
refresh the cached classification.

Steam's on-screen keyboard sends text through gamescope's private
`gamescope_input_method_manager` protocol (`compositor/input_method.rs`), which
Steam binds on `GAMESCOPE_WAYLAND_DISPLAY`. Each committed character is typed on
the seat keyboard with the key, and Shift when needed, that produces it in the
session's own keymap; editing actions are Enter, Backspace, Delete and the arrow
keys. A character the layout lacks is typed through a temporary keymap. Without
the protocol Steam falls back to XTest and remaps a keycode
(`XChangeKeyboardMapping`) for every character; each remap reaches every X
client as `MappingNotify`, and Wine rebuilds its keyboard tables on it, which
made the game hitch on every key. The global is offered at version 2, so
Steam does not send version 3's pointer requests.

Controller Guide shortcuts are described in
[configuration](CONFIGURATION.md#streamcontrolgamepadhome_button). Prefer physical
Guide or the explicit Back+Start policy so games receive real Select holds.
Activation rumble deadlines preserve every held button; disconnect drops all
per-controller shortcut state.

DEBUG logs report classification, cursor, virtual-device creation, native color
transactions, X11 window retirement, iconic acknowledgements
and restores, and capture path transitions (`direct`,
`composited`); rendering itself does not emit per-frame INFO messages. Window,
focus and overlay transitions use the `focus` target and need it enabled
(for example `MOONSHINE_LOG=moonshine_core=debug,focus=debug`).

### Keyboards and mice from the sandbox

The compositor's seat reads no evdev devices, so a keyboard or mouse that an
application creates through the sandbox's uinput proxy (a remapper such as
AntiMicroX, for example) would reach nothing: the package's udev rule keeps it
from the desktop too. In Game Mode the proxy therefore also relays such devices
to the seat (`sandbox/uinput_seat.rs`). The real device still receives every
write; the relay opens no host devices. The real device has no SysRq key (see
`uinput_proxy::acts_on_host`), so Print Screen reaches the application through
the relay only.

| Device | Relayed |
| --- | --- |
| Keyboard keys, mouse buttons `BTN_LEFT`–`BTN_TASK`, relative X/Y and wheels | Yes |
| Absolute mouse: mouse buttons and only `ABS_X`/`ABS_Y`, with ranges | Yes, normalized to the output |
| Any gamepad or joystick button, pen or tablet button, `INPUT_PROP_DIRECT`, contact-only `BTN_TOUCH` | No: kernel path only |
| Set up by a 32-bit caller (another `input_event` layout) | No |

Capabilities are those the kernel accepted, frozen at `UI_DEV_CREATE`; a
device that is destroyed and set up again is classified again. Events are
collected until `SYN_REPORT` and sent as one frame: relative motion is summed,
a high-resolution wheel value replaces the legacy one in the same frame, and
key repeats (value 2) are dropped because Wayland clients repeat keys
themselves. A frame of more than 256 events, or one marked `SYN_DROPPED`, is
discarded and releases the device's held input instead.

`compositor/input.rs` records who holds each key and mouse button: the client
or a relayed device. The first press reaches the seat and only the last
release does, so a key the client and a remapper both hold stays down until
both let go. Destroying a device, closing its file or stopping the proxy
releases what that device holds; the client's reset releases only the
client's input. Text from Moonlight and Steam's on-screen keyboard is typed
through separate Smithay keyboard sources, so its Shift and Ctrl taps never
release a key held by the client or a device. A modifier held by either still
applies to the typed text.

Delivery never blocks the proxy. Each proxy has a mailbox of 1024 units (one
per message plus one per event) and posts one wake on the input channel while
it is not empty; the compositor drains it at the end of the dispatch. When the
mailbox would overflow, its contents are replaced by one barrier that releases
every key and button held by sandbox devices, and further sandbox messages are
dropped until the compositor takes it. The client's input does not pass
through the mailbox and is unaffected. Desktop Mode gets no relay and ignores
the wake.

The relay mirrors writes rather than reading the kernel's evdev queue, so the
kernel's axis filtering and key repeat are not reproduced, and touch, pens,
controller axes and force feedback are not relayed.

## Color and output changes

Direct export preserves the source format and color metadata. Composition
converts each surface in its existing texture draw to the primary scene
encoding; HDR composition exports BT.2020/PQ.
`sRGB`, BT.2020/PQ and scRGB linear frames are distinct: scRGB requires gamut/PQ
conversion in the encoder on direct export, while PQ input is already encoded. Do not
replace them with a generic HDR boolean or insert an SDR intermediate.
Output-mode changes retire pools until their buffers are consumed; coordinate
resolution/refresh/HDR changes with the session epoch rather than resizing only
the scene. See [native HDR](NATIVE_PRESENTATION.md), [PyroWave ownership](PYROWAVE.md#gpu-path-and-ownership) and
[reconnect validation](reconnect-validation.md).

## Foreground application reporting

`FocusWindows::window` is the primary application selected by
`pick_primary_focus_and_override` and installed by `apply_focus`. Reporting uses
that window, independently of the `input` and `pointer` windows and of the
overlay, notification and dropdown/override roles. The existing classification,
Steam focus contract, candidate filtering and ranking remain authoritative.
XDG popups are tracked separately from primary toplevel windows.

`foreground.rs` resolves nonempty, trimmed display metadata. XWayland uses
Smithay's cached title (`_NET_WM_NAME`, then `WM_NAME`), then window class and
instance. Native Wayland uses XDG role attributes: title, then app ID. No Steam
manifest, process scan or numeric focus ID is used for reporting. Applications
may expose captions or technical classes/app IDs rather than a friendly game
name; absent metadata produces `None` and the UI falls back to the launch entry.

Focus selection and no-candidate paths publish through a session-scoped Tokio
watch sender, suppressing identical values. XWM `Title`/`Class` notifications
and XDG `title_changed` refresh only the selected window, without dirtying
rendering or recalculating focus. Existing XDG `app_id_changed` handling also
refreshes the fallback name. Window retirement/destruction reuses normal focus
selection. A client disconnect does not clear the channel; only compositor
focus/lifetime events change its contents.

The window in which the player [chooses a profile](PROFILES.md#the-selection-in-the-stream) is Pyroshine's own, known by its app ID
and process. It has the lowest rank of all windows (`WindowMetadata::gives_way`) and is never reported.

## Limits for applications

The compositor serves every application of the session on one thread of the server's process. A
stack that overflows there, an allocation that fails, or Xlib's reaction to a lost connection ends the
whole service, with the web interface and the game, and a thread that never comes back does so at the
end of the session's teardown. So what an application can ask for is bounded:

| Limit | Beyond it | Where |
| --- | --- | --- |
| 64 subsurfaces in each other, 64 popups on each other, no popup that is its own ancestor | The application is disconnected | `handlers/limits.rs` |
| 8,192 surfaces of all applications | The application that makes one more is disconnected | `handlers/limits.rs` |
| 1,024 rectangles of an opaque region | The region is ignored; it is only a hint | `handlers/limits.rs` |
| 4 million pixels of a pointer or notification that is copied for the encoder or the client | GLES draws it into the frame; the client shows its own arrow | `cursor.rs` |
| 2,048 pixels on a side of a pointer that the client draws, before and after scaling | The client shows its own arrow | `client_cursor.rs` |
| 16 clipboard transfers at once in each direction, and 16 requests to X11 applications for what they copied, until those answer | The next paste gets nothing | `clipboard.rs` |
| 64 MiB, and five seconds, for what an X11 application pastes from a Wayland one | It gets nothing | `clipboard.rs` |
| 2 GiB for all that X11 applications paste from Wayland ones and from the client during a session | They get nothing more | `clipboard.rs` |

For subsurfaces it does not matter in which order a program builds the tree: the depth is counted upwards and downwards.
For popups only the parents count. A program that makes the lowest surface a popup last can have a longer chain, which
Smithay follows in a loop. Its tree of popups, which it walks by recursion, does not get deeper than the limit: closed
popups are removed from it before a new one is added, and a program that makes a surface a popup twice at the same time is
disconnected. Otherwise Smithay would place a new popup below the older popup of its parent's surface. A
program that makes a surface a window twice at the same time is disconnected, too: each time would add a window that no limit
counts. Closing the window and making the surface one again is allowed.
The compositor's thread has a stack of 16 MiB as a second guard.

Xlib and Smithay each have a connection to the session's X server, and any X11 application can close
them with `XKillClient`. Xlib then ends the process, unless both its I/O error handler and the connection's
exit handler do something else (`x11_focus/xlib.rs`). They only mark the connection as lost. Nothing uses it from then
on, and the event loop ends the session, as it does when XWayland itself ends. The exit handler needs
libX11 1.7 (2020); with an older one the server logs a warning and is not protected.

Handling an X11 event asks the X server several things and waits for each answer. XWayland gives one only after
5 ms while its Wayland socket is full, and nobody reads that meanwhile. So the compositor reads it whenever a window is
mapped (`read_xwayland`, `state/processes.rs`). It must not do so in `XwmHandler::xwm_state`, which Smithay also calls
while it has a window locked: a commit that is read there can wait for the same lock for good.

A reset of the GPU loses the compositor's OpenGL context. Mesa's driver for AMD ends the process if a context did
not ask to be told, so the compositor's asks for the notification (`gl_context.rs`), and the compositor looks for a
loss after each frame that it composed. A loss ends the session; the server and its web interface go on. If the driver has no
such notification, the context is an ordinary one, and the log has a warning.

Smithay cannot ask for the notification, and it takes a context that it did not create for a shared one, which costs a fence for each
texture. So Smithay creates the context, and `egl.rs` adds the notification to its call of `eglCreateContext`. The pointer that it
replaces for that is Smithay's own, for the whole process and without a lock. Every context therefore comes from `egl.rs`, which
replaces it once before the first one; `clippy.toml` refuses Smithay's own functions elsewhere.

## Validation and runtime checks

### Automated tests

Foreground tests cover metadata fallbacks, deduplicated publication, missing
metadata, session lifetime/reconnect isolation, DTO compatibility, private
D-Bus `GetSession`/`SessionChanged` updates without lifecycle changes, Home page
rendering and tray fallback. The ignored
`foreground_follows_primary_focus_titles_and_window_lifetime` XWayland test
checks game/launcher transitions, title updates, notification/overlay input
separation and destruction. Run it with the other `xwayland_tests` below on a
GPU host; it is not exercised by ordinary unit tests.

Unit tests cover cursor activation/idle/hide, real Wayland resource replacement
and destruction, scene extras and automatic restoration, capture configuration,
cropping/scaling/rotation, Steam classification transitions, notification focus
and dropdown exclusion, unchanged focus-contract suppression, and controller
kind/policy parsing. Native color tests cover transactional surface declarations,
PQ/scRGB distinction, metadata isolation, SDR transitions and cleanup.
`focus` tests cover the overlay open/close
cycle (modes 2, 1 and 0, opacity 0), input routing back to the game, role
cleanup for an overlay destroyed without being hidden or unmapped, the Steam
focus contract for XWayland and native Wayland games alone and below the
overlay (modes 1 and 2, repeated cycles), and Steam's base-layer control
overriding Wayland activation; `sandbox::uinput_seat` tests cover device
classification (gamepads, tablets, touchscreens and 32-bit callers excluded),
frame assembly, wheel deduplication, absolute normalization and oversized
frames, `sandbox_queue_tests` the mailbox's bound and overload barrier, and
`compositor::input` tests key and button ownership across the client and
devices and typed text that leaves held keys down; `cursor` tests
cover the hide hold (reverted hides never presented, sustained hides presented
after one frame, no exposure of an inactive or destroyed cursor). They do not
prove Steam or game behavior on hardware.

`hostile_tests` plays programs that exceed the [limits](#limits-for-applications), once against
Smithay alone, without a GPU, and in ignored tests against the whole compositor with XWayland. Another program must be served all the time.

The ignored `xwayland_tests` start the compositor and XWayland on a GPU host (no
session or systemd units). The `game_restored_when_steam_*` tests replay the
Steam overlay sequence observed with Grim Dawn (overlay takes keyboard focus,
game requests iconic, overlay hidden by property or opacity) and require the game
to return to `NormalState`; `keyboard_focus_taken_by_steam_is_reclaimed` moves X
focus to a Steam window and to `None` and requires the game to get it back,
`steam_browser_subwindow_keeps_focus_when_overlay_closes` requires a browser
subwindow focused inside Steam's window to keep focus when a game is exited from
the overlay, `input_focus_window_is_raised_in_the_x_stack` requires the X pointer
to be over the overlay while it is the input focus and over the game again after
it closes, `steam_overlay_over_a_fitted_game_keeps_its_own_scale` requires
pointer input to map 1:1 onto a full-size overlay above a 1920x1080 game fitted
down to the 1280x720 output and through the game's transform again once it
closes, `windowed_game_is_shown_at_its_size_and_place` requires a windowed game
to keep the position it asks for, to be captured 1:1 there with black (not
Steam's window) around it and pointer input mapped 1:1 onto it but not onto
Steam's window, and a game larger than the output to be fitted down around its
own place,
`fullscreen_game_above_the_stream_resolution_is_fitted_not_cropped` requires a
fullscreen game larger than the stream to keep its size, XWayland's screen to
cover it, pointer input to reach its far corner, and a smaller request to restore
the output size,
`native_toplevel_resize_preserves_the_edges_of_a_retained_buffer` reads back
the four corners during 16:9 and 16:10 live resizes, with a retained full
buffer and with an opaque subsurface over transparent and opaque shells. It
checks capture before and after the application applies the configure, where
absolute pointer input lands, and how relative movement is bounded,
`big_picture_created_above_the_stream_size_fills_the_stream` requires Steam's
window, created at 1280x800, to fill half-screen and 720p streams from the start,
after asking for that size again, and across a resume at another size,
`maximized_window_frame_overhang_keeps_the_stream_size` requires a maximized
window's frame overhang to leave the window at the output size and the screen
unchanged, also on a screen grown for a larger game,
`sandbox_keyboard_and_pointer_reach_the_focused_window` requires a relayed
device's key, motion, click and scroll to reach the focused window, its key to
stay down while the client presses and releases the same key, and the
device's removal to release it, and
`x11_errors_on_destroyed_focus_windows_are_not_fatal` requires asynchronous X
errors from vanished windows to leave the process running:

```sh
cargo test -p moonshine-core --all-features --lib -- --ignored xwayland_tests
```

### Hardware acceptance

For foreground reporting, run these checks with the web interface's **Home** page open. They
require a GPU host, Moonlight, Steam and a game; automated metadata tests do not
establish real game behavior:

1. Launch the **Steam** Moonlight entry. Confirm **Home** and the tray report Steam
   and Session details retain its Moonlight name and application ID.
2. Launch a Proton/XWayland game such as Grim Dawn. Confirm the prominent name
   changes to the game while the Moonlight name/ID remain unchanged. Exit the
   game and confirm the name returns to Steam.
3. While the game runs, trigger a Steam notification, open/close the Steam
   overlay, and exercise dropdowns/tooltips. Confirm the reported name follows
   primary focus and stays on the game while only overlay/input roles change.
4. Launch a native Wayland application inside the session. Confirm its XDG
   title (or app ID fallback) is shown, including a live title change. Close it
   and confirm the next primary application is reported. Also test an XWayland
   caption change and a window without a title when practical.
5. Disconnect Moonlight without ending the session. Confirm the foreground name
   remains available; reconnect and confirm title/focus updates continue. End
   the session and confirm its foreground details disappear. Start another
   session and confirm no previous game's name carries over.

These checks need a GPU host with `/dev/dri`, a client and Steam. Run the server
with DEBUG logging (`MOONSHINE_LOG=moonshine_core=debug,focus=debug`).

1. **Direct export.** Run a fullscreen workload with an explicitly hidden cursor
   and no extra content. Confirm the capture path is `direct` or
   `direct+late`, and check GPU utilization and frame latency.
2. **Cursor.** Expose the cursor, leave the mouse idle for more than three
   seconds, and navigate a game (for example Grim Dawn) using only a controller.
   Visible cursor composition must persist; an explicit application hide must
   immediately restore direct eligibility.
3. **Notifications.** Hold controller input while a Steam notification appears,
   updates and disappears. The notification must be captured, game input must
   continue uninterrupted, and no focus-contract rewrites may occur.
4. **Overlay and menus.** Open and close the Steam overlay and small interactive
   menus. Confirm visibility, pointer/controller routing, the mode-2 keyboard
   split and immediate restoration. With a native Wayland Proton game, also
   open the game's controller settings from the overlay, return and close it:
   Steam's settings must stay visible and the controller must return to the
   game. Repeat with Steam Input enabled and
   disabled to separate Steam routing from virtual-device delivery. Include a
   fullscreen Proton game that minimizes on focus loss (for example Grim Dawn):
   open and close the overlay at least ten times, in `capture_mode = "auto"` and
   `"composited"`. The game must return immediately; the log shows
   `WM_CHANGE_STATE iconic acknowledged` when it minimized. In Big Picture,
   open the overlay over a game and choose **Exit game**, then select a game's
   Play button, settings and Steam Input icons with the controller: each must
   be highlighted (Play green) every time.
5. **Simultaneous games.** Launch a Vulkan game, then a second one without
   closing the first, and switch between them through Steam at least ten times,
   then close the second, continue the first and relaunch the second. The
   selected game must always show its own picture, with no persistent black
   frame, and `direct` must return when the scene is eligible. Each game
   must retain its actual compositor-visible surface.
6. **Controller cursor.** In a game whose own controller support moves a
   visible cursor (for example Grim Dawn under Proton), move it continuously
   with the controller, then with the mouse, alternating repeatedly. The cursor
   must not flash or jump and clicks must land at it, although DEBUG logs still
   show rapid `Cursor state changed` hide/show requests. An application-hidden
   cursor must disappear within a frame and plain controller gameplay must not
   show one.
7. **Controllers.** Test arrival, duplicate arrival, update before arrival,
   active-mask removal and reconnect at indices 0 and 15, plus native
   PlayStation motion/touch/rumble and forced emulation policies.
8. **Formats.** Repeat with H.264, HEVC, AV1, PyroWave, HDR, YUV 4:4:4, output
   scaling and a static screen. HDR render format and color metadata must stay
   intact, with no CPU capture, extra frame queue or GPU-to-CPU transfer.
9. **Keyboard and mouse remappers.** In Game Mode, run AntiMicroX (or another
   uinput remapper) with a profile that maps controller buttons to keys, mouse
   movement, clicks and the wheel. Each must reach the game. Hold a mapped key,
   then disconnect and reconnect the client, and kill the remapper with
   `SIGKILL` while a key is held: the key must be released and must not repeat.
   Steam Input's own controllers must keep working beside it.
