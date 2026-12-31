# Native controller streaming

Set `[stream.control.gamepad] emulation = "auto"` to preserve supported native
controller models that Nightjar reports. Every virtual controller is a uhid
device that a kernel HID driver binds, so the host needs `/dev/uhid` and hidraw
access; see [installation](INSTALLATION.md).

Native Steam recognition and physical USB/Bluetooth behavior require acceptance
on a real host. Automated report tests establish mapping and lifetime contracts,
not Steam's recognition. Valve exposes a subset of firmware features, as below.

## Models and capability boundaries

| Physical model / client detection | Wire family / subtype | Host virtual identity | Extra controls | Motion | Touch | Feedback / limits |
| --- | --- | --- | --- | --- | --- | --- |
| Generic Xbox / SDL Xbox family | Xbox / none | The configured Xbox fallback (Xbox Wireless Controller `045e:0b20` by default) | Per pad | No | No | Rumble and trigger rumble |
| Elite Series 1 / Microsoft `02e3` | Xbox / Elite | Bluetooth uhid `045e:0b22`, Elite Series 2 | Four paddles | No | No | Rumble and trigger rumble; paddles depend on SDL firmware/profile exposing them |
| Elite Series 2 / Microsoft `0b00`, `0b05`, `0b22` | Xbox / Elite + Series 2 | Bluetooth uhid `045e:0b22` | Four paddles | No | No | Rumble and trigger rumble; Steam Elite recognition unverified |
| Classic Steam Controller / Valve `1101`, `1102`, `1105`, `1106`, `1142` | Steam / classic | USB uhid `28de:1102` (`hid-steam`) | Two rear grips | Gyro/accel when SDL exposes them | No physical contact API in audited SDL builds | Classic SDL rumble is unsupported; pulse haptics unsupported |
| Steam Deck built-in / Valve `1205` | Steam / Deck | USB uhid `28de:1205` (`hid-steam`) | Four rear buttons; QAM | Gyro/accel when SDL exposes them | Two pads with audited SDL3 + sdl2-compat; none with native SDL2 | Native simple rumble forwarded; pulse waveforms unsupported; no controller battery report |
| Steam family without a model (upstream Moonlight's Deck) | Steam / none or both | USB uhid `28de:1302`, the 2026 Steam Controller (hidraw only) | Four rear buttons | Gyro/accel | Two trackpads | Rumble |
| Generic PlayStation | PS / none | The configured PlayStation fallback (DualSense `054c:0ce6` by default) | Per pad | Yes | Yes | Per pad |
| DualSense or DUALSHOCK 4 named by Nightjar | PS / identity | USB or Bluetooth uhid `054c:0ce6` or `054c:05c4`, whatever the fallback | None | Yes | Yes | Per pad |
| DualSense Edge / Sony `054c:0df2` | PS / Edge | USB or Bluetooth uhid `054c:0df2` | Four native Edge controls | Yes | Yes | Rumble, LED, adaptive triggers, battery |
| Nintendo / SDL Nintendo family | Nintendo / none | USB uhid `057e:2009` (`hid-nintendo`) | None | Yes | No | Rumble |
| 8BitDo Ultimate 2 Wireless / `2dc8:6012` | none; named by Nightjar | USB uhid `2dc8:6012` (`hid-generic`) | L4, R4, PL and PR | Yes | No | Rumble, battery |
| 8BitDo Pro 3 / `2dc8:6009` | none or Nintendo; named by Nightjar | USB uhid `2dc8:6009` (`hid-generic`) | L4, R4, PL and PR | Yes | No | Rumble, battery |
| 8BitDo Pro 2 / `2dc8:6003`, `6006` | none or Nintendo; named by Nightjar | USB uhid `2dc8:6006` (`hid-generic`) | PL and PR | Yes | No | Rumble, battery |
| 8BitDo Ultimate 2C Wireless on Bluetooth / `2dc8:301b` | none; named by Nightjar | Bluetooth uhid `2dc8:301b` (`hid-generic`) | L4 and R4 | No | No | None |
| Unknown family with motion | none | The `motion_profile` pad (DualSense by default) | None | Yes | Per pad | Per pad |

All rows still require physical regression checks. SDL sensors, battery,
rumble and touch capabilities are queried per opened device, never assumed from
its model. A mapping lacking paddles cannot be repaired by host identity metadata.
Elite onboard profiles can suppress independent paddle events in SDL; use an
unmapped hardware profile when testing. Both Elite generations become an Elite
Series 2 over Bluetooth LE: Linux has no uhid-compatible Series 1 transport, and
SDL reads the paddles from the Series 2 Bluetooth report. The GIP keyboard PID
`0b02` is deliberately excluded.

**Controller type** offers Auto and the available virtual profiles in
[the configuration reference](CONFIGURATION.md#streamcontrolgamepad).
Selecting a model forces its virtual identity. The client's capabilities still
determine which physical controls and feedback it can use. Existing
`nintendo` and `playstation` settings retain their original semantics.

In Auto, choose one of the following fallbacks:

- **Generic Xbox fallback** offers Xbox Wireless Controller (default) and
  Xbox Elite Wireless Controller Series 2. An explicit Elite announcement
  selects Elite. The game receives independent paddle events when the client
  transmits them.
- **Generic PlayStation fallback** offers DualSense (default), DUALSHOCK 4 and
  DualSense Edge. An explicit Edge announcement selects Edge, and a DualSense
  or DUALSHOCK 4 that Nightjar names keeps its own model.
- **Unknown controller with motion** applies only to unknown controllers with
  a gyroscope or accelerometer. It defaults to DualSense and also offers
  DualSense Edge, DUALSHOCK 4, Switch Pro Controller and the 2026 Steam
  Controller. **Off** uses an Xbox Wireless Controller without motion.

Apply changes by restarting Pyroshine.

## Use an 8BitDo controller's extra buttons

Use Nightjar on Windows, macOS or Linux with an 8BitDo Ultimate 2 Wireless, Ultimate 2C
Wireless, Pro 2 or Pro 3. In Auto, the game then sees that same controller, and
Steam can assign its extra buttons separately.

1. Put the controller in D-input mode. An Ultimate 2 Wireless on its 2.4 GHz
   receiver starts in it when you hold **B** while you turn it on; it needs a
   current firmware in the controller and the receiver. On Bluetooth it is
   always in this mode. X-input and Switch mode do not report the extra buttons.
2. Leave the extra buttons unassigned in 8BitDo's Ultimate Software. An assigned
   button sends the button it stands for instead of its own.
3. On a Linux client, let your user read the controller directly. Save this rule
   as `/etc/udev/rules.d/71-8bitdo.rules`, run
   `sudo udevadm control --reload-rules`, and reconnect the controller:

   ```udev
   KERNEL=="hidraw*", ATTRS{idVendor}=="2dc8", MODE="0660", TAG+="uaccess"
   KERNEL=="hidraw*", KERNELS=="*:2DC8:*", MODE="0660", TAG+="uaccess"
   ```

4. If Steam runs on the client, turn Steam Input off for Nightjar. Otherwise
   Nightjar sees Steam's virtual Xbox controller.
5. In the stream, open the controller's settings in Steam and turn on its extra
   buttons if Steam asks.

Games that run without Steam Input or SDL see a plain gamepad, which some do not
support. For such a game, set **Controller type** to **DualSense Edge**, which
also has four extra buttons, or to **Xbox Wireless Controller**.

## Choose the Sony controller transport

1. Open **Settings → Controllers & keyboard** and set **Sony controller transport**
   to **Bluetooth** (the default) or **USB**. Use **Library** to override it for an
   individual game. This setting applies when the selected virtual model is
   DUALSHOCK 4, DualSense or DualSense Edge, including models selected in Auto.
2. Apply the server restart and start a new session. The virtual controller uses
   the chosen HID transport even when the physical controller connects to the
   client over a different bus. USB controller audio interfaces are unavailable.

For a discovered application, set these fields in its existing override. For a
manual application, use the same fields in its existing entry.

```toml
gamepad_emulation = "dualsense_edge"
gamepad_sony_transport = "usb"
```

For local verification use [`moonshine-pad-test`](#drive-a-virtual-pad-without-a-client)
with `--kind dualshock4-usb`, `dualsense-usb` or `dualsense-edge-usb`. Compare launch, hotplug and reconnect,
including touchpad, motion, LED, rumble, and adaptive triggers on supported clients.
For Windows-side enumeration and notifications through Wine or Proton, use the
[Lutris controller hotplug probe](../examples/controller-hotplug/README.md).

## Choose a controller for a game

1. Open **Library** and edit the manual application, or open **Overrides** for
   the discovered game. Choose **Controller type** to select a profile.
2. Select **DUALSHOCK 4** for a game that expects that model, or **Xbox Wireless Controller** for a
   game that expects Xbox input. **Inherit** uses the saved global setting.
   **Auto** explicitly selects the automatic policy for this game. Each fallback can also be inherited or overridden individually.
3. Save, apply the server restart from the web interface, and start a new
   session. Reconnects to a retained session keep that session's policy.
   Reset a discovered game's settings through its override editor.

To edit the configuration file for a discovered game, use its stable catalog
key from Library. For a manual app, put the same setting in its existing
`[[application]]` entry.

```toml
[[application_override]]
key = "lutris:example-game"
gamepad_emulation = "dualshock4"
```

A host DEBUG log shows the arrival metadata,
selected profile, applied policy, and whether a device was created, reused or
replaced. An update from a client that sends no arrival also logs compatibility
creation. Reusing the same virtual model refreshes the trigger motor
capability and touch layout. A layout change releases existing contacts.
To verify what the game receives, check the virtual VID/PID on the host
and inspect the controller from inside the game's sandbox or desktop session.

## PlayStation Options at connection

Some tvOS sessions report Back (Share) held from startup and send Back
plus Home for Options. Pyroshine handles this before the native Home
mapping and the touchpad shortcut, including with mouse emulation disabled.
It requires a PlayStation touchpad controller advertising Start and Back
without Home.

In **Settings → Controllers & keyboard → Controllers**, turn on
**Moonlight tvOS Share and Options workaround** if Share seems stuck or
Options opens the Home menu with Moonlight on Apple TV. Save and start a new
session. This global setting is off by default: the server recognizes the
pattern only from controller capabilities and button reports, so other
clients, such as Moonlight on iPhone and iPad, can match it too.

Pyroshine filters the first Share press when it coincides with another
button press, stick or trigger activation, or touchpad contact or movement
on the same controller. A button already held before Share stays held.
Because touch and button packets can arrive in either order, the first
isolated Share report may wait up to 32 ms for a matching contact. Other
controls pass through immediately. Background sensor and battery reports
do not count as gestures. The filter resets on reconnect or controller removal.

When the client reports the hidden Share button alone and then releases it
with no other buttons down, Pyroshine sends one 60 ms native Share tap.
It cannot recover the physical hold duration. The tap cannot activate Home
or change touchpad mode. A client that clears the stuck bit on its own
can look identical to a real release.

After an optional neutral arrival report, Back plus Home without shoulder
buttons on the first input is treated as Start. If Back arrives alone
first, the combination must arrive after at least two seconds of continuous
Back. An intentional combination matching the startup pattern is
indistinguishable on the wire.

While active, this correction removes stuck Back, translates Home to Start
and preserves other buttons, including direct Start with L1. Releasing
Back, reporting normal Start without L1 or pressing both shoulders ends
the correction. Each controller and connection is independent.

If the first Share press only clears the client's held state, release it
and press it again. Pyroshine cannot reconstruct a press from neutral input.

## Use a controller touchpad as a mouse

In Game Mode, you can use the controller touchpad to control the session pointer.

1. Open **Settings → Controllers & keyboard → Touchpad mouse** to change the
   global policy. In Library, edit an app's settings to override it for one game.
2. Select **Mouse only** to send controller contacts and clicks to the session
   pointer. **Native and mouse** also passes the original controller input
   through. A game that handles the native pad may respond twice in
   this mode. **Native** is the default.
3. Set **Touchpad mode shortcut** to **Share**, **Options** or **L3 + R3**.
   On a controller that announces touchpad input, hold the selected button
   or chord for 500 ms to advance through **Native**,
   **Mouse only**, and **Native and mouse** in that order. Release the shortcut
   buttons before switching again. The first press
   advances from the configured mode. **Share** also covers Create on
   PlayStation controllers. The shortcut leaves normal button input and
   the configured Home shortcut available. A 150 ms pulse on the weak motor
   at full strength confirms a switch on controllers that advertise vibration.
   Game rumble takes priority.
   The selected mode is kept per controller slot for the session, including
   reconnects. A new session starts in the configured mode.
4. Set pointer speed and choose tap or physical press, two-finger right-click
   and lower-right-corner right-click. Keep the pad physically pressed to drag.
   Drag one finger to move the pointer and two to scroll vertically or
   horizontally. Tap with two fingers or tap the lower-right corner with
   one finger to right-click. Pyroshine holds small initial movements for
   up to 60 ms to let the second finger join. A larger drag moves the
   pointer immediately. **Two-finger scrolling** is on by default in mouse
   mode and can be turned off separately. Save and start a new session after
   applying the configuration.

Pointer movement, scrolling, taps and contact-based right-clicks require controller touch
packets from the client. A client that sends only a touchpad press can still
trigger a left press. The browser player uses the standard Gamepad API mapping
and currently sends no controller contact packets. A PlayStation pad's click
can work if its browser exposes the extra button. Forcing Xbox for a game still
allows contact-based mouse emulation when the client sends the required data.
In Game Mode Pyroshine sends the pointer to the isolated compositor, whose
seat receives injected input. The packaged udev rule keeps the sandboxed
controller's native touchpad out of the host desktop's libinput seat.

Desktop Mode always forwards native touchpad input to the virtual controller.
Pyroshine disables its touchpad mouse gestures and mode shortcut to avoid
duplicate pointer events. Pointer movement depends on the desktop's input
settings and a virtual controller with a touchpad, such as a DUALSHOCK 4.
An Xbox profile has no native touchpad. The Moonlight tvOS button workaround
applies in both modes when enabled.


## Client and protocol

[Moonlight iOS/tvOS](https://github.com/moonlight-stream/moonlight-ios/blob/master/Limelight/Input/ControllerSupport.m)
reports both GameController PlayStation classes as one wire family. Its
supported-button mask maps the framework's Share control to `MISC_FLAG` and
the named paddle controls to the four paddle bits.
[Moonlight Qt](https://github.com/moonlight-stream/moonlight-qt/blob/master/app/streaming/input/gamepad.cpp)
groups SDL PS3, PS4 and PS5 types into the same wire family and reports the
buttons exposed by the active SDL mapping. Pyroshine uses the family and
explicit subtype to select a profile. Button suffixes describe available
controls and can vary with platform and mapping.

Pyroshine represents a native model as bits of the 16-bit arrival
capability field, which no other meaning uses:

| Capability | Value | Required family / meaning |
| --- | --- | --- |
| DualSense Edge | `0x0200` | PS |
| Xbox Elite | `0x0400` | Xbox; without Series 2 modifier selects Series 1 |
| Classic Steam Controller | `0x0800` | Steam |
| Steam Deck | `0x1000` | Steam |
| Elite Series 2 modifier | `0x2000` | Xbox with Elite bit; alone selects no subtype |

The 16-byte arrival packet, 34-byte input packet, supported-button mask and
existing motion/touch/battery packets do not change. Four paddle bits remain
`0x00010000`, `0x00020000`, `0x00040000`, `0x00080000`.
Controller touchpad index is at payload byte 3, after reserved byte 2.

A client that names no model gets generic family behavior, including Xbox for
Valve. The host never guesses Elite, Edge or Deck from supported buttons. A
Steam pad with no or contradictory Valve model bits becomes the 2026 Steam
Controller, which has every control of both. Unknown future bits do not
change recognized models.

### Client identification

Nightjar names each controller's USB identity in Rubylight's
`ControllerIdentity` input packet (magic `0x55000080`; after the magic:
controller `u8`, reserved `u8`, vendor `u16` LE, product `u16` LE, reserved
`u16`). It sends the packet on the gamepad's channel just before the arrival,
and only to a host whose `/serverinfo` lists `ControllerIdentityVersion`, which
Pyroshine sets to `1`.

The arrival of that controller number takes the identity once
(`GamepadInfo::identified`). For the identities below it sets the family and
model bits of the table above, so the same native models follow. A DualSense
or DUALSHOCK 4 has no model bit: the identity names its model directly, ahead
of `playstation_fallback`. An 8BitDo pad has no family on the wire either: its identity names its
model for an arrival of unknown family, and for the Pro 2 and Pro 3 also for a
Nintendo one, because newer SDL versions count these two to that family. An arrival
that already carries a model bit keeps it, other identities change nothing,
and an identity still pending when the controlling peer changes is dropped.
The identity only refines an arrival of unknown family or of the family in the
table. Nightjar sends the hardware's identity even when its **Emulated
controller** or **Connect as** setting picks another type, so an arrival of a
different family is the user's choice and stays as it is:

| Vendor | Products | Family and model |
| --- | --- | --- |
| `045e` | `02e3` | Xbox, Elite (Series 1) |
| `045e` | `0b00`, `0b05`, `0b22` | Xbox, Elite Series 2 |
| `28de` | `1101`, `1102`, `1105`, `1106`, `1142` | Steam, classic Steam Controller |
| `28de` | `1205` | Steam, Steam Deck |
| `28de` | `1302`–`1304` | Steam, no model bit: the 2026 Steam Controller |
| `054c` | `0df2` | PS, DualSense Edge |
| `054c` | `0ce6` | PS, DualSense |
| `054c` | `05c4`, `09cc`, `0ba0` | PS, DUALSHOCK 4 |
| `2dc8` | `6012` | Unknown, 8BitDo Ultimate 2 Wireless |
| `2dc8` | `301b` | Unknown, 8BitDo Ultimate 2C Wireless |
| `2dc8` | `6003`, `6006` | Unknown or Nintendo, 8BitDo Pro 2 |
| `2dc8` | `6009` | Unknown or Nintendo, 8BitDo Pro 3 |

Nightjar also sends a Switch 2 controller's C button as button flag
`0x00400000` once the field is present. No virtual pad reads that flag, so the
press has no effect.

## Host identities, mapping and lifetime

`VirtualIdentity` (`ProfileKind` in `control/input/virtual_pad/`) models
generic Xbox, Elite, DualSense, Edge, DUALSHOCK 4, Switch Pro, the 2026 Steam
Controller, classic Steam, Deck and four 8BitDo pads. It drives both creation and slot
comparison. Different models destroy the previous device before reusing the
slot; identical models reuse it. Supported-button/capability changes unrelated
to hardware identity update arrival metadata without unplugging it.

| SDL / Moonlight | Xbox Elite report | Classic Valve report | Deck Valve report |
| --- | --- | --- | --- |
| PADDLE1 | Byte 19 bit 0, upper right | Right grip, byte 10 bit 0 | R4, byte 13 bit 2 |
| PADDLE2 | Byte 19 bit 1, upper left | Left grip, byte 9 bit 7 | L4, byte 13 bit 1 |
| PADDLE3 | Byte 19 bit 2, lower right | Unused | R5, byte 10 bit 0 |
| PADDLE4 | Byte 19 bit 3, lower left | Unused | L5, byte 9 bit 7 |

Each pad is a `VirtualPad`: a uhid device with the model's HID descriptor and
reports, written by one `virtual-pad` thread that also answers the kernel's
feature, output and set-report requests. Pad state is kept in Moonlight units
(m/s², deg/s, SDL axes) and each profile converts it to its native report.

The Elite pad is the generic Xbox Bluetooth descriptor with the Series 2 report
(20 bytes, the profile at byte 17 left at 0, paddles at byte 19). Its first
button field declares 16 buttons, so SDL 3.4 uses its raw Elite parser, which
reads the paddles, rather than the descriptor-based one, which does not.
`hid-microsoft` binds `0b22` with force feedback. Steam's own recognition must
be evaluated separately; a passing evdev test is not proof of Elite
recognition.

The 8BitDo pads (`eightbitdo.rs`) follow SDL's `SDL_hidapi_8bitdo.c`. The kernel
has no driver for them, so `hid-generic` makes a gamepad with 24 buttons, and SDL
and Steam read the extra buttons and motion from `hidraw`. Their paddle order is
the one of SDL's mappings:

| SDL / Moonlight | Ultimate 2 Wireless, Pro 3 | Pro 2 | Ultimate 2C Wireless |
| --- | --- | --- | --- |
| PADDLE1 | R4, byte 10 bit 1 | PR, byte 8 bit 2 | R4, byte 8 bit 5 |
| PADDLE2 | L4, byte 10 bit 0 | PL, byte 8 bit 5 | L4, byte 8 bit 2 |
| PADDLE3 | PR, byte 8 bit 2 | Unused | Unused |
| PADDLE4 | PL, byte 8 bit 5 | Unused | Unused |

The face button bits of the Pro 2 and Pro 3 follow their Nintendo labels, so the
lower button is bit 1 there and bit 0 on the Ultimate pads.

SDL has no clock to read in the Ultimate 2 Wireless' reports. It takes each report
on USB as one millisecond of motion, because the receiver sends 1000 a second. This
pad therefore reports every millisecond and never in between
(`Profile::fixed_rate`); up to eight button changes wait for the next reports, so
a short tap is not lost. Do not send its changes at once: every extra report
would make the gyroscope turn too far. The Pro pads carry a microsecond clock, which
they announce in feature report 6, and send changes at once.

The report descriptor of the Ultimate 2 Wireless is the one of a real receiver in
D-input mode, which also sends 1000 reports a second. The other three are assembled
from it and from SDL's layout, and have not been compared with real controllers.

The Valve pads (`steam_native.rs`) create a vendor HID application collection
with native Valve USB input and feature reports. Classic uses state message 1,
Deck state message 9. This is actual report generation, not an Xbox backend
with Valve VID/PID substituted. It supplies a stable per-slot serial,
model/update-period attributes, settings read/write and native simple-rumble
command handling. Unsupported calibration, firmware, pulse or waveform requests
return an error; no physical calibration or quaternion is invented. Their names
are Valve's own (`Steam Controller`, `Steam Deck`) without the sandbox suffix;
the sandbox still recognizes them by their HID `phys` tag.

Reports go out every 4 ms for Deck and 10 ms for classic, matching the
advertised reader intervals, and immediately on a state change. The pad's
destructor stops and joins its thread, then sends `UHID_DESTROY`, before slot
reuse. Feedback uses the owner-switchable route and never blocks the pad's
thread; after revocation, feedback cannot be sent to another peer until that
peer claims the device.

Classic left axes multiplex stick and normalized D-pad state in native reports.
D-pad directions reconstruct directional pad positions, not physical trackpad
coordinates. The right normalized axis pair is represented in the native right
pad fields; original touch state, pressure and full physical pad coordinates
cannot be recovered from this client path. Do not interpret this as trackpad
parity. No client HID polling or SDL replacement is introduced.

Deck touch packets preserve pad index, coordinates and pressure. Contact lifetime
uses DOWN/MOVE/UP/CANCEL events; low pressure is not a release. CANCEL_ALL and
ownership neutralization clear both contacts. Right pad click can use the
existing TOUCHPAD flag when mapped. The SDL2 API cannot transport SDL3's separate
left pad click or stick capacitive-touch misc slots; these are unavailable.
Motion converts Moonlight degrees/s and m/s² back to the native signed IMU units
and coordinate frame. No orientation quaternion is derived from stale samples.

Neutralization releases all extended/ordinary buttons, triggers, sticks, contacts
and gyro rate. Acceleration retains the last gravity/orientation sample. Active
mask removal destroys the slot; stream ownership loss neutralizes it and clears
feedback routing while retaining the native device for reconnect. Session end
destroys all devices. Home shortcuts preserve extended bits through timers.

## Sources and dependency maintenance

The report and event contracts are grounded in authoritative implementations:

- [Linux hid-microsoft](https://github.com/torvalds/linux/blob/master/drivers/hid/hid-microsoft.c): Xbox Bluetooth identities and force feedback.
- [Linux hid-playstation](https://github.com/torvalds/linux/blob/master/drivers/hid/hid-playstation.c), [hid-nintendo](https://github.com/torvalds/linux/blob/master/drivers/hid/hid-nintendo.c): DualSense/Edge/DUALSHOCK 4 and Switch Pro reports.
- [SDL 8BitDo HIDAPI](https://github.com/libsdl-org/SDL/blob/main/src/joystick/hidapi/SDL_hidapi_8bitdo.c) and [its mappings](https://github.com/libsdl-org/SDL/blob/main/src/joystick/SDL_gamepad.c): 8BitDo report layout, sensor timing, rumble and paddle order.
- [Linux hid-steam](https://github.com/torvalds/linux/blob/master/drivers/hid/hid-steam.c): controller interface selection, state layouts, feature/serial commands and rumble.
- [SDL2 USB IDs](https://github.com/libsdl-org/SDL/blob/SDL2/src/joystick/usb_ids.h) and [controller list](https://github.com/libsdl-org/SDL/blob/SDL2/src/joystick/controller_list.h): transport identities.
- [SDL2 normalized mappings](https://github.com/libsdl-org/SDL/blob/SDL2/src/joystick/SDL_gamecontroller.c), [Xbox HIDAPI](https://github.com/libsdl-org/SDL/blob/SDL2/src/joystick/hidapi/SDL_hidapi_xboxone.c), [classic Steam HIDAPI](https://github.com/libsdl-org/SDL/blob/SDL2/src/joystick/hidapi/SDL_hidapi_steam.c), [Deck HIDAPI](https://github.com/libsdl-org/SDL/blob/SDL2/src/joystick/hidapi/SDL_hidapi_steamdeck.c): input availability and profile limits.
- [Pinned SDL3 Deck driver](https://github.com/libsdl-org/SDL/blob/release-3.4.18/src/joystick/hidapi/SDL_hidapi_steamdeck.c), [classic driver](https://github.com/libsdl-org/SDL/blob/release-3.4.18/src/joystick/hidapi/SDL_hidapi_steam.c) and [Xbox driver](https://github.com/libsdl-org/SDL/blob/release-3.4.18/src/joystick/hidapi/SDL_hidapi_xboxone.c): runtime-specific touch, paddle and feedback support.

The virtual pads need no library or packaging beyond the `uhid` module and the
device rules.

## Validation

### Automated validation

Run the [workspace checks](../CONTRIBUTING.md#run-the-checks). Input tests include model/fallback policies,
wire decoding, same-slot replacement, owner transfer, active-mask removal,
reconnect, neutralization and Edge regressions. Each profile's tests check its
identity, report mapping (Edge and Elite paddles, the Elite descriptor's size
against its report, Valve touchpads and motion units), feature replies and
output-report feedback.

```sh
cargo test --locked -p moonshine-core session::stream::control::input
```

With `/dev/uhid` access, the device tests create real pads and check their
sandbox tags and that every pad's thread is joined on destruction:

```sh
MOONSHINE_TEST_DEVICES=1 cargo test -p moonshine-core gamepad::compatibility_tests -- --ignored --test-threads 1 --nocapture
```

### Drive a virtual pad without a client

`moonshine-pad-test --kind <kind>` creates one pad of any model and drives it
for `evtest`, SDL or Steam checks. It needs access to `/dev/uhid`.

The pad is tagged like one of a Game Mode session. Where
`72-pyroshine-isolation.rules` is installed, as with every package, its nodes
belong to the `pyroshine` group, and programs on your desktop, Steam included,
cannot open them. Let the user at the seat open the tool's pads until the next
restart:

1. Add a temporary rule. Its name must sort after the isolation rule and before
   `73-seat-late.rules`:

   ```sh
   sudo tee /run/udev/rules.d/72-z-pad-test.rules >/dev/null <<'EOF'
   SUBSYSTEM=="hidraw", ATTRS{uevent}=="*HID_PHYS=moonshine/moonshine-pad-test/*", TAG+="uaccess"
   SUBSYSTEM=="input", KERNEL=="event*|js*", ATTRS{uevent}=="*HID_PHYS=moonshine/moonshine-pad-test/*", TAG+="uaccess"
   EOF
   sudo udevadm control --reload
   ```

2. Start the tool without `--session`: the rule matches only its default session
   name, so the pads of real sessions stay isolated. For example, press the first
   paddle once a second:

   ```sh
   cargo run -p moonshine-tools --bin moonshine-pad-test -- --kind dualsense-edge --buttons 0x10000 --seconds 60
   ```

3. Remove the rule when you are done:

   ```sh
   sudo rm /run/udev/rules.d/72-z-pad-test.rules
   sudo udevadm control --reload
   ```

### Physical and Steam acceptance

Record host/client revisions, kernel, SDL runtime, Steam version, model,
connection transport and active controller profile. Automated tests do not complete
this procedure. Require an Elite Series 2, classic Steam Controller and actual
Steam Deck client where available.

1. Install matching client/protocol/host builds and existing device rules. Use
   `emulation = "auto"`, enable host DEBUG creation logs and client SDL DEBUG
   arrival logs. Confirm exact VID/PID, family/subtype, supported paddle mask,
   sensor and touch capabilities. No per-input INFO logging is needed.
2. Inspect `/proc/bus/input/devices`, `udevadm info --attribute-walk
   --name=/dev/input/eventN`, and `evtest /dev/input/eventN`. Confirm the
   Elite under `/sys/bus/hid/devices/*:045E:0B22.*` bound to `hid-microsoft`
   and all four paddles independently in an SDL test utility. Inspect Valve
   uhid under `/sys/bus/hid/devices/*:28DE:1102.*` or `*:28DE:1205.*`, its
   driver binding and hidraw permissions. uhid devices are not listed by
   `lsusb`. Confirm no stale or duplicate devices.
3. Open Steam's controller settings. Require the intended native Elite/classic
   Steam/Deck identity and independent controls in its layout editor. Bind every
   rear control to a different action; press individually, together and release.
   Check ordinary buttons, D-pad, Guide, sticks and both analog triggers with
   Steam Input enabled and disabled where meaningful. Evdev success alone is
   insufficient; record failures separately from backend mapping tests.
4. For Elite, verify all four rear buttons with an unmapped physical profile.
   Test main-motor and trigger rumble with both physical generations, over USB
   and Bluetooth where available.
   Check low/full analog trigger values and ordinary-button isolation.
5. For classic Steam, check both rear grips, pad-derived D-pad/right axes,
   stick and sensors. Full physical touch contacts and SDL rumble are unavailable
   in the audited path. Record native Steam feature/calibration failures rather
   than claiming full firmware emulation.
6. For Deck, check R4/L4/R5/L5, QAM, sticks, triggers and sensors. With pinned
   SDL3/sdl2-compat verify left/right contacts, independent movement, low-pressure
   contacts, release and cancellation in the host layout. With native SDL2 mark
   contacts unavailable. Test simple rumble separately from unsupported pulse
   haptic effects and unavailable left pad click/stick touch controls.
7. For each 8BitDo pad, start it in D-input mode and confirm its VID/PID in the DEBUG
   log and in Steam. Check every extra button alone and together, the face buttons
   against their positions, rumble, and battery. Turn the controller by exactly 360
   degrees with gyro aiming and compare it with the same controller connected to the
   host: a different angle means that the report rate is wrong.
8. Hold all rear controls, disconnect the physical controller, reconnect, replace
   with a different model in the same slot, and restore it. Changed models must
   unplug/recreate; same identity arrivals must reuse. No rear button may stick.
9. Repeat while disconnecting/reconnecting the stream, transferring ownership,
   retaining a session, stopping it and switching between single/multiple
   controllers at indices 0 and 15. Feedback must go only to the current owner.
10. Repeat in explicit Xbox/PlayStation/Nintendo modes. Xbox must show generic
   `045e:0b20`; no native subtype may override this selection. Repeat baseline
   standard Xbox, DualSense, Edge and Nintendo checks, including Edge motion,
   touch, all four controls, adaptive triggers, LED, rumble and battery as in
   [Edge acceptance](DUALSENSE_EDGE.md#physical-and-steam-acceptance-procedure).
11. Exercise old-client/new-host and new-client/old-host combinations. Require
    ordinary controls and existing family fallback; record missing native features
    as expected version limitations. Build Nix and Windows packages in their
    supported environments before release.

### Per-game profiles and touchpad mouse acceptance

1. Stream the same game with a DUALSHOCK 4 and a DualSense. Record the client
   version, arrival family and capabilities, virtual VID/PID and model seen by
   the game. Compare Auto, DUALSHOCK 4 and Xbox on cold starts. Include a
   stock client that sends no model subtype.
2. With the stream stopped, edit a scanned game's profile, rescan, and check
   that the change follows the discovered key. Start the game, reconnect to the
   retained session, then start a different game. Verify the retained session's
   model and the other game's inherited selection.
3. With a client that sends contacts, use Mouse only and a forced Xbox profile.
   Check one-finger motion, tap, a physical click and drag, two-finger and
   lower-right clicks, and scroll in both directions. Hold the configured shortcut
   mid-contact with the mode switch enabled to check that no click is carried
   to the other route. Hold the pad click and the remote mouse button together.
   Release either input first, remove the pad, and reconnect while holding a
   button. Check that the pointer never keeps a stale hold.
4. In Game Mode with a DUALSHOCK 4 virtual controller, use
   `udevadm info --query=property --name=/dev/input/eventN` on its touchpad
   node and check for `LIBINPUT_IGNORE_DEVICE=1`. Move and click the touchpad
   in Native, Mouse only and Native and mouse. Check the selected response
   inside the stream and confirm the host desktop pointer stays still.
   In both mouse modes, alternate two-finger taps and one-finger strokes
   several times. Check that the pointer moves after each right-click.
   With Moonlight on tvOS, check that moves for finger 0 keep arriving
   after moving both fingers. The [ENet receive path](../vendor/tokio-enet/LOCAL_CHANGES.md)
   takes movements only until the next reliable controller update.
   Then scroll for several seconds with one finger stationary. Check that
   the pointer stays still during scrolling and moves after both fingers
   lift and a new one-finger stroke begins. Briefly lift and replace one
   finger while the other continues moving. Check that scrolling resumes
   when the remaining contact moves again.
   When a mode change or disconnect clears the gesture, the debug log
   summarizes contact starts, moves and releases, pointer and scroll output,
   recovered moves, expired contacts and two-finger gestures interrupted
   by a new contact before the second release. Repeat with staggered lifts
   and movement of the remaining finger. Reconnect in Native, release the
   shortcut, then hold it again for 500 ms and check for Mouse only.
   Repeat with Options as the first input after resume, before touching
   the pad. Verify one change per hold, then disconnect with the client
   shortcut and verify that it does not trigger an extra change.
   In a controller tester, press Cross first after resume. Check that Cross
   works without Share staying down. Release Share and test a deliberate
   Share chord. Repeat with the workaround disabled in a new session and
   compare the virtual buttons with the original client reports.
5. Start Desktop Mode with **Mouse only** and **Options** configured.
   Check native contacts and clicks on a virtual DUALSHOCK 4. Hold Options
   and verify Start reaches the application without a mode change or pulse.
   Check pointer movement with desktop touchpad support enabled and disabled.
   Repeat after reconnecting.

### Diagnosing a stalled touchpad

With debug logging enabled, reproduce the stall, drag one finger for two
seconds, hold and release the shortcut, then disconnect. Filter the journal
for `Touchpad` and `Remote relative motion`. The shortcut or mouse route
must be configured for controller diagnostics.

- `Touchpad controller announced` shows the retained mode and shortcut
  availability. `Touchpad shortcut transition` shows arming, early release
  and waiting for release. Check for `Touchpad mode changed` after 500 ms.
- `inferred_options=true` identifies an Options press recovered from a
  client-emulated Home press. Compare a gamepad tester with the
  [native mapping](#playstation-options-at-connection). A neutral report
  cannot identify a physical Share press.
- `Touchpad input window` summarizes incoming controller reports and contacts
  even in Native. A new report closes the window after one second. A switch
  or disconnect closes it early. `shortcut_reports` counts reports with
  the complete enabled shortcut down. The `*_seen` fields show whether
  individual shortcut or Home buttons appeared before remapping, even in
  separate reports. `moves` groups finger IDs 0, 1 and
  all others. `unbound` counts touches received without a controller identity.
  Shortcut transitions are logged at debug level. Contact edges require trace
  logging. The two share a limit of 12 events per window.
- `active` counts tracked mouse contacts on each pad. `pointer_total` and
  `scroll_total` count generated events since the gesture state was reset.
  In Game Mode, compare pointer output with the compositor's relative motion
  count at disconnect. This includes other remote mice and controllers and
  excludes sandbox devices. It measures delivery to the compositor, not
  whether a game locked or displayed the pointer.
